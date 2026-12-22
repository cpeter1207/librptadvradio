//! ABI 4 whole-session radio engine.
//!
//! One prepared session owns independent receive and transmit workers.  The
//! workers may run concurrently, but each has exactly one serial callback
//! owner.  Their only shared mutable state is exchanged through atomics.

use std::cell::UnsafeCell;
use std::ffi::{c_int, c_void};
use std::mem::size_of;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::{
    CtcssRenderStateConfig, DcsTurnoffConfig, SignalModeConfig, TxCompleteConfig,
    calibrated_test_tone, ctcss_client, dcs_client, receive_path, receive_profiles,
    receive_qualification, rx_cpu_saver,
    transmit_signaling::{self, TransmitSignaling},
};

pub(crate) const NATIVE_SAMPLE_RATE_HZ: u32 = 48_000;
pub(crate) const CANONICAL_CHANNELS: u32 = 2;
pub(crate) const ABI_VERSION: u32 = 5;
pub(crate) const OK: c_int = 0;
pub(crate) const INVALID_ARGUMENT: c_int = -1;
pub(crate) const PROVIDER_FAILED: c_int = -2;
pub(crate) const FRAME_COUNT_EXCEEDED: c_int = -3;
pub(crate) const UNSUPPORTED: c_int = -4;
pub(crate) const NOT_READY: c_int = -5;
pub(crate) const BUSY: c_int = -6;

const EVENT_CAPACITY: usize = 64;
/// Minimum native speech lookback using the existing audible delay storage.
const VAD_PREROLL_FRAMES: u32 = 7680;
const MAX_SIGNED_PCM_LEVEL: u32 = i16::MAX as u32;
const VALID_CTCSS_TONE_MASK: u64 = (1_u64 << ctcss_client::TONE_COUNT) - 1;

/// External processing function prepared by an adapter.
pub(crate) type ProcessFn = unsafe extern "C" fn(
    context: *mut c_void,
    input: *const f32,
    output: *mut f32,
    frame_count: u32,
) -> c_int;

/// Setup-time warm-up function for one external processing object.
pub(crate) type WarmFn = unsafe extern "C" fn(context: *mut c_void, frame_count: u32) -> c_int;

/// Advance a bypassed prepared processor without producing output.
pub(crate) type BypassFn = unsafe extern "C" fn(context: *mut c_void, frame_count: u32) -> c_int;

/// Exact-frame program-ring render function.
pub(crate) type RingRenderFn = unsafe extern "C" fn(
    context: *mut c_void,
    output: *mut f32,
    frame_count: u32,
    result: *mut ProgramRingResult,
) -> c_int;

/// Prepared, borrowed mono processor port.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ProcessorPort {
    pub(crate) context: *mut c_void,
    pub(crate) process_f32: Option<ProcessFn>,
    pub(crate) bypass: Option<BypassFn>,
    pub(crate) warm: Option<WarmFn>,
}

impl Default for ProcessorPort {
    fn default() -> Self {
        Self {
            context: ptr::null_mut(),
            process_f32: None,
            bypass: None,
            warm: None,
        }
    }
}

/// Prepared, borrowed rate-adjusting program-ring consumer port.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ProgramRingPort {
    pub(crate) context: *mut c_void,
    pub(crate) render_f32: Option<RingRenderFn>,
    pub(crate) warm: Option<WarmFn>,
}

impl Default for ProgramRingPort {
    fn default() -> Self {
        Self {
            context: ptr::null_mut(),
            render_f32: None,
            warm: None,
        }
    }
}

/// One program-ring observation returned by its provider.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RingObservation {
    pub(crate) occupancy_frames: u32,
    pub(crate) reserve_frames: u32,
    pub(crate) target_frames: u32,
    pub(crate) capacity_frames: u32,
    pub(crate) ratio: f64,
    pub(crate) underrun_samples: u64,
    pub(crate) overrun_samples: u64,
    pub(crate) concealment_samples: u64,
}

/// Sample-associated local-receiver state returned with rendered program PCM.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProgramRingResult {
    pub(crate) observation: RingObservation,
    pub(crate) receiver_keyed: u32,
    pub(crate) ctcss_decoded_index: i32,
    pub(crate) dcs_valid: u32,
    pub(crate) preserve_timing: u32,
}

impl Default for ProgramRingResult {
    fn default() -> Self {
        Self {
            observation: RingObservation::default(),
            receiver_keyed: 0,
            ctcss_decoded_index: -1,
            dcs_valid: 0,
            preserve_timing: 0,
        }
    }
}

/// Immutable native receive-detector configuration.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ReceiveConfig {
    pub(crate) noise_filter_profile: u32,
    pub(crate) squelch_open_level: u32,
    pub(crate) squelch_hysteresis: u32,
    pub(crate) ctcss_decoder_gain: f32,
    pub(crate) vox_threshold: i32,
    pub(crate) vox_hang_ms: i32,
    pub(crate) ctcss_enabled: u32,
    pub(crate) ctcss_tone_mask: u64,
    pub(crate) ctcss_relax: u32,
    pub(crate) dcs_enabled: u32,
    pub(crate) dcs_code: i32,
    pub(crate) dcs_inverted: u32,
    pub(crate) cpu_saver_enabled: u32,
    pub(crate) native_squelch_delay_frames: u32,
    pub(crate) vad_mode: u32,
    pub(crate) vad_hang_ms: u32,
    pub(crate) vad_external_delay: u32,
}

impl Default for ReceiveConfig {
    fn default() -> Self {
        Self {
            noise_filter_profile: 0,
            squelch_open_level: 0,
            squelch_hysteresis: 0,
            ctcss_decoder_gain: 0.0,
            vox_threshold: 0,
            vox_hang_ms: 0,
            ctcss_enabled: 0,
            ctcss_tone_mask: 0,
            ctcss_relax: 0,
            dcs_enabled: 0,
            dcs_code: 0,
            dcs_inverted: 0,
            cpu_saver_enabled: 0,
            native_squelch_delay_frames: 0,
            vad_mode: 0,
            vad_hang_ms: 1000,
            vad_external_delay: 0,
        }
    }
}

/// Immutable receiver source and qualification policy.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct QualificationConfig {
    pub(crate) carrier_source: u32,
    pub(crate) subaudible_source: u32,
    pub(crate) subaudible_override: u32,
    pub(crate) advanced_transport: u32,
    pub(crate) radio_duplex: u32,
    pub(crate) rx_on_delay_blocks: u32,
    pub(crate) tx_off_delay_blocks: u32,
}

/// Immutable transmitter signaling and renderer configuration.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TransmitConfig {
    pub(crate) ctcss_transmit_enabled: u32,
    pub(crate) default_ctcss_frequency_tenths_hz: i32,
    pub(crate) mapped_ctcss_frequency_tenths_hz: [i32; ctcss_client::TONE_COUNT],
    pub(crate) tone_off_mode: u32,
    pub(crate) ctcss_turnoff_duration_ms: i32,
    pub(crate) ctcss_turnoff_phase_shift_degrees: f64,
    pub(crate) ctcss_turnoff_tail_tone_hz: f64,
    pub(crate) dcs_transmit_enabled: u32,
    pub(crate) dcs_turnoff_enabled: u32,
    pub(crate) dcs_turnoff_duration_ms: i32,
    pub(crate) receiver_blanking_ms: i32,
    pub(crate) tx_settle_time_ms: i32,
    pub(crate) cpu_saver_enabled: u32,
    pub(crate) dcs_code: i32,
    pub(crate) dcs_inverted: u32,
    pub(crate) dcs_peak: f32,
    pub(crate) ctcss_peak: f32,
    pub(crate) output_a_route: u32,
    pub(crate) output_b_route: u32,
    pub(crate) output_a_tone_gain: f32,
    pub(crate) output_a_tone_bias: f32,
    pub(crate) output_b_tone_gain: f32,
    pub(crate) output_b_tone_bias: f32,
}

impl Default for TransmitConfig {
    fn default() -> Self {
        Self {
            ctcss_transmit_enabled: 0,
            default_ctcss_frequency_tenths_hz: 0,
            mapped_ctcss_frequency_tenths_hz: [0; ctcss_client::TONE_COUNT],
            tone_off_mode: 0,
            ctcss_turnoff_duration_ms: 0,
            ctcss_turnoff_phase_shift_degrees: 0.0,
            ctcss_turnoff_tail_tone_hz: 0.0,
            dcs_transmit_enabled: 0,
            dcs_turnoff_enabled: 0,
            dcs_turnoff_duration_ms: 0,
            receiver_blanking_ms: 0,
            tx_settle_time_ms: 0,
            cpu_saver_enabled: 0,
            dcs_code: 0,
            dcs_inverted: 0,
            dcs_peak: 0.0,
            ctcss_peak: 0.0,
            output_a_route: 0,
            output_b_route: 0,
            output_a_tone_gain: 0.0,
            output_a_tone_bias: 0.0,
            output_b_tone_gain: 0.0,
            output_b_tone_bias: 0.0,
        }
    }
}

/// Validated setup for a runtime or prepared owner update.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct SessionConfig {
    pub(crate) struct_size: u32,
    pub(crate) abi_version: u32,
    pub(crate) generation_id: u64,
    pub(crate) native_sample_rate_hz: u32,
    pub(crate) interleaved_channels: u32,
    pub(crate) maximum_receive_frame_count: u32,
    pub(crate) maximum_transmit_frame_count: u32,
    pub(crate) publication_interval_ms: u32,
    pub(crate) receive_channel: u32,
    pub(crate) receive_input_gain: f32,
    pub(crate) receive: ReceiveConfig,
    pub(crate) qualification: QualificationConfig,
    pub(crate) transmit: TransmitConfig,
    /// Skip settling after an observed unkey interval shorter than this duration.
    pub(crate) tx_settle_grace_ms: u64,
}

const SESSION_CONFIG_PREFIX_SIZE: usize = std::mem::offset_of!(SessionConfig, tx_settle_grace_ms);
const DEFAULT_TX_SETTLE_GRACE_MS: u64 = 10_000;

/// Copy the caller-sized session record, defaulting the optional settle grace tail.
unsafe fn read_session_config(config: *const SessionConfig) -> Option<SessionConfig> {
    if config.is_null() {
        return None;
    }
    let supplied_size = unsafe { config.cast::<u32>().read_unaligned() } as usize;
    if supplied_size < SESSION_CONFIG_PREFIX_SIZE {
        return None;
    }
    if supplied_size >= size_of::<SessionConfig>() {
        return Some(unsafe { config.read_unaligned() });
    }
    let mut result = SessionConfig {
        tx_settle_grace_ms: DEFAULT_TX_SETTLE_GRACE_MS,
        ..SessionConfig::default()
    };
    // The old ABI's complete prefix may be followed by no accessible tail.
    unsafe {
        ptr::copy_nonoverlapping(
            config.cast::<u8>(),
            ptr::from_mut(&mut result).cast::<u8>(),
            SESSION_CONFIG_PREFIX_SIZE,
        );
    }
    result.struct_size = size_of::<SessionConfig>() as u32;
    Some(result)
}

/// Borrowed prepared processing and ring objects for one session.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct SessionPorts {
    pub(crate) struct_size: u32,
    pub(crate) receive_deemphasis: ProcessorPort,
    pub(crate) receive_filter: ProcessorPort,
    pub(crate) receive_ctcss_notch: [ProcessorPort; ctcss_client::TONE_COUNT],
    pub(crate) receive_noise_reduction: ProcessorPort,
    pub(crate) receive_dynamics: ProcessorPort,
    pub(crate) transmit_program: ProcessorPort,
    pub(crate) transmit_dcs_normal_filter: ProcessorPort,
    pub(crate) transmit_dcs_turnoff_filter: ProcessorPort,
    pub(crate) program_ring: ProgramRingPort,
    /// Prepared 55 Hz CTCSS tail notch, selected until carrier loss.
    pub(crate) receive_ctcss_tail_notch: ProcessorPort,
}

impl Default for SessionPorts {
    fn default() -> Self {
        Self {
            struct_size: size_of::<Self>() as u32,
            receive_deemphasis: ProcessorPort::default(),
            receive_filter: ProcessorPort::default(),
            receive_ctcss_notch: [ProcessorPort::default(); ctcss_client::TONE_COUNT],
            receive_noise_reduction: ProcessorPort::default(),
            receive_dynamics: ProcessorPort::default(),
            transmit_program: ProcessorPort::default(),
            transmit_dcs_normal_filter: ProcessorPort::default(),
            transmit_dcs_turnoff_filter: ProcessorPort::default(),
            program_ring: ProgramRingPort::default(),
            receive_ctcss_tail_notch: ProcessorPort::default(),
        }
    }
}

// Preserve the existing Boolean override as bit zero in the same ABI-4 word.
const RECEIVE_TONE_OVERRIDE: u32 = 1;
const RECEIVE_EXTERNAL_COR_VALID: u32 = 2;
const RECEIVE_EXTERNAL_COR_PRESENT: u32 = 4;
const RECEIVE_EXTERNAL_TONE_VALID: u32 = 8;
const RECEIVE_EXTERNAL_TONE_PRESENT: u32 = 16;

/// Hardware/control snapshots consumed by the receive worker.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct ReceiveInput {
    pub(crate) hardware_carrier: u32,
    pub(crate) parallel_carrier: u32,
    pub(crate) hardware_subaudible: u32,
    pub(crate) parallel_subaudible: u32,
    /// Bit0 tone override; bit1 external COR valid; bit2 external COR present.
    pub(crate) subaudible_override: u32,
}

/// Sized profiled input. Values are normalized booleans, not raw pin polarity.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct ProfileReceiveInput {
    pub(crate) struct_size: u32,
    pub(crate) controls: ReceiveInput,
    pub(crate) hardware_cor: u32,
    pub(crate) hardware_cor_valid: u32,
    pub(crate) external_ctcss: u32,
    pub(crate) external_ctcss_valid: u32,
}

/// Sized profiled result, leaving the existing unsized result unchanged.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct ProfileReceiveResult {
    pub(crate) struct_size: u32,
    pub(crate) result: ReceiveResult,
    pub(crate) external_ctcss: u32,
    pub(crate) external_ctcss_valid: u32,
}

/// Prepared logical actions; the hardware adapter still owns safety admission.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PreparedOutputs {
    pub(crate) logical_ptt: u32,
    pub(crate) external_ctcss_enable: u32,
}

/// PCM and actions observed atomically on the serial TX owner's call boundary.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct ProfileTransmitResult {
    pub(crate) struct_size: u32,
    pub(crate) result: TransmitResult,
    pub(crate) outputs: PreparedOutputs,
}

/// Hardware/control snapshots consumed by the transmit worker.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct TransmitInput {
    pub(crate) external_ptt_request: u32,
    pub(crate) physical_ptt_applied: u32,
    pub(crate) render_admitted: u32,
    pub(crate) ctcss_inhibit: u32,
    pub(crate) calibrated_test_tone: u32,
    pub(crate) forced_ctcss_tenths_hz: i32,
}

/// Immediate result of one receive callback.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ReceiveResult {
    pub(crate) generation_id: u64,
    pub(crate) first_sample_index: u64,
    pub(crate) frame_count: u32,
    pub(crate) carrier_active: u32,
    pub(crate) subaudible_active: u32,
    pub(crate) receiver_keyed: u32,
    pub(crate) ctcss_decoded_index: i32,
    pub(crate) dcs_valid: u32,
    pub(crate) rssi_peak: i16,
    pub(crate) rssi_updated: u32,
    pub(crate) ctcss_decoder_peak: f32,
    pub(crate) input_peak: f32,
    pub(crate) input_rms: f32,
    pub(crate) input_rail_samples: u64,
    pub(crate) output_peak: f32,
    pub(crate) output_rms: f32,
    pub(crate) output_rail_samples: u64,
    pub(crate) periodic_status_due: u32,
    pub(crate) raw_receiver_keyed: u32,
    pub(crate) rf_burst_id: u64,
    pub(crate) vad_mode: u32,
    pub(crate) vad_voice_active: u32,
    pub(crate) vad_score: f32,
    pub(crate) vad_voice_sample_index: u64,
    pub(crate) vad_preroll_frames: u32,
}

/// Immediate result of one transmit callback.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TransmitResult {
    pub(crate) generation_id: u64,
    pub(crate) first_sample_index: u64,
    pub(crate) frame_count: u32,
    pub(crate) logical_ptt: u32,
    pub(crate) transmitter_state: i32,
    pub(crate) selected_ctcss_tenths_hz: i32,
    pub(crate) program_peak: f32,
    pub(crate) program_rms: f32,
    pub(crate) program_rail_samples: u64,
    pub(crate) output_peak: f32,
    pub(crate) output_rms: f32,
    pub(crate) output_rail_samples: u64,
    pub(crate) periodic_status_due: u32,
    pub(crate) program_ring: RingObservation,
}

/// Event class emitted by one serial callback owner.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EventKind {
    #[default]
    None = 0,
    Carrier = 1,
    Subaudible = 2,
    ReceiverKeyed = 3,
    CtcssDecode = 4,
    DcsDecode = 5,
    Ptt = 6,
    CtcssTransmit = 7,
    ReceiverBlanking = 8,
    ProviderFailure = 9,
}

/// One generation-tagged observable edge.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Event {
    pub(crate) generation_id: u64,
    pub(crate) sample_index: u64,
    pub(crate) kind: u32,
    pub(crate) value: i32,
}

/// Lock-free aggregate snapshot suitable for meters and diagnostics.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub(crate) generation_id: u64,
    pub(crate) receive_frames: u64,
    pub(crate) transmit_frames: u64,
    pub(crate) receive_input_peak: f32,
    pub(crate) receive_input_rms: f32,
    pub(crate) receive_ctcss_decoder_peak: f32,
    pub(crate) receive_output_peak: f32,
    pub(crate) receive_output_rms: f32,
    pub(crate) transmit_program_peak: f32,
    pub(crate) transmit_program_rms: f32,
    pub(crate) transmit_output_peak: f32,
    pub(crate) transmit_output_rms: f32,
    pub(crate) receive_input_rail_samples: u64,
    pub(crate) receive_output_rail_samples: u64,
    pub(crate) transmit_program_rail_samples: u64,
    pub(crate) transmit_output_rail_samples: u64,
    pub(crate) provider_failures: u64,
    pub(crate) receive_event_drops: u64,
    pub(crate) transmit_event_drops: u64,
    pub(crate) carrier_active: u32,
    pub(crate) subaudible_active: u32,
    pub(crate) receiver_keyed: u32,
    pub(crate) logical_ptt: u32,
    pub(crate) ctcss_decoded_index: i32,
    pub(crate) dcs_valid: u32,
    pub(crate) program_ring: RingObservation,
    pub(crate) raw_receiver_keyed: u32,
    pub(crate) rf_burst_id: u64,
    pub(crate) vad_mode: u32,
    pub(crate) vad_voice_active: u32,
    pub(crate) vad_score: f32,
    pub(crate) vad_voice_sample_index: u64,
    pub(crate) vad_preroll_frames: u32,
}

#[derive(Clone, Copy)]
struct Ports {
    receive_deemphasis: ProcessorPort,
    receive_filter: ProcessorPort,
    receive_ctcss_notch: [ProcessorPort; ctcss_client::TONE_COUNT],
    receive_noise_reduction: ProcessorPort,
    receive_dynamics: ProcessorPort,
    transmit_program: ProcessorPort,
    transmit_dcs_normal_filter: ProcessorPort,
    transmit_dcs_turnoff_filter: ProcessorPort,
    receive_ctcss_tail_notch: ProcessorPort,
}

struct ReceiveWorker {
    ports: Ports,
    config: ReceiveConfig,
    detector: receive_path::ReceivePath,
    vad: crate::vad::SpeechVad,
    vad_needs_reset: bool,
    qualification: receive_qualification::Config,
    qualification_state: receive_qualification::State,
    cpu_saver_enabled: bool,
    cpu_saver_state: crate::RxCpuSaverState,
    per_sample_noise_gate: bool,
    ctcss_enabled: bool,
    dcs_enabled: bool,
    receive_channel: usize,
    input_gain: f32,
    maximum_frames: usize,
    publication_interval_frames: u64,
    next_publication_frame: u64,
    sample_index: u64,
    previous_carrier: bool,
    previous_subaudible: bool,
    previous_keyed: bool,
    previous_ctcss: i32,
    previous_dcs: bool,
    input_mono: Vec<f32>,
    delay: Vec<f32>,
    delay_index: usize,
    delay_valid: usize,
    vad_mode: u32,
    work_a: Vec<f32>,
    work_b: Vec<f32>,
    work_c: Vec<f32>,
}

struct TransmitWorker {
    ports: Ports,
    signaling: TransmitSignaling,
    programme_delay: crate::transmit_playout::Playout,
    maximum_frames: usize,
    publication_interval_frames: u64,
    next_publication_frame: u64,
    sample_index: u64,
    ctcss_peak: f32,
    dcs_peak: f32,
    dcs_enabled: bool,
    output_a_route: OutputRoute,
    output_b_route: OutputRoute,
    output_a_tone_gain: f32,
    output_a_tone_bias: f32,
    output_b_tone_gain: f32,
    output_b_tone_bias: f32,
    output_voice_gain: [f32; 2],
    ctcss_tx: ctcss_client::Transmit,
    dcs: dcs_client::Transmit,
    test_tone: calibrated_test_tone::State,
    program: Vec<f32>,
    processed: Vec<f32>,
    ctcss: Vec<f32>,
    dcs_normal_raw: Vec<f32>,
    dcs_normal_filtered: Vec<f32>,
    dcs_turnoff_raw: Vec<f32>,
    dcs_turnoff_filtered: Vec<f32>,
    active: Vec<u8>,
}

#[derive(Clone, Copy)]
enum OutputRoute {
    Disabled,
    Voice,
    Tone,
    Composite,
    AuxiliaryVoice,
    Speaker,
}

impl OutputRoute {
    fn parse(value: u32) -> Result<Self, c_int> {
        match value {
            0 => Ok(Self::Disabled),
            1 => Ok(Self::Voice),
            2 => Ok(Self::Tone),
            3 => Ok(Self::Composite),
            4 => Ok(Self::AuxiliaryVoice),
            6 => Ok(Self::Speaker),
            _ => Err(INVALID_ARGUMENT),
        }
    }

    fn requires_ptt(self) -> bool {
        !matches!(self, Self::Disabled | Self::Speaker)
    }

    fn voice(self) -> bool {
        matches!(
            self,
            Self::Voice | Self::Composite | Self::AuxiliaryVoice | Self::Speaker
        )
    }

    fn tone(self) -> bool {
        matches!(self, Self::Tone | Self::Composite)
    }

    /// Speaker programme follows playout admission; RF routes keep their keyed spans.
    fn admitted(self, keyed: bool, render_admitted: bool) -> bool {
        if matches!(self, Self::Speaker) {
            render_admitted
        } else {
            keyed
        }
    }
}

struct SharedState {
    logical_ptt: AtomicBool,
    receiver_blanking_ms: AtomicI32,
}

struct AtomicSnapshot {
    receive_frames: AtomicU64,
    transmit_frames: AtomicU64,
    receive_input_peak: AtomicU32,
    receive_input_rms: AtomicU32,
    receive_ctcss_decoder_peak: AtomicU32,
    receive_output_peak: AtomicU32,
    receive_output_rms: AtomicU32,
    transmit_program_peak: AtomicU32,
    transmit_program_rms: AtomicU32,
    transmit_output_peak: AtomicU32,
    transmit_output_rms: AtomicU32,
    receive_input_rails: AtomicU64,
    receive_output_rails: AtomicU64,
    transmit_program_rails: AtomicU64,
    transmit_output_rails: AtomicU64,
    provider_failures: AtomicU64,
    carrier: AtomicBool,
    subaudible: AtomicBool,
    receiver_keyed: AtomicBool,
    logical_ptt: AtomicBool,
    decoded_ctcss: AtomicI32,
    dcs_valid: AtomicBool,
    ring_occupancy: AtomicU32,
    ring_reserve: AtomicU32,
    ring_target: AtomicU32,
    ring_capacity: AtomicU32,
    ring_ratio: AtomicU64,
    ring_underruns: AtomicU64,
    ring_overruns: AtomicU64,
    ring_concealment: AtomicU64,
    raw_receiver_keyed: AtomicBool,
    rf_burst_id: AtomicU64,
    vad_mode: AtomicU32,
    vad_voice_active: AtomicBool,
    vad_score: AtomicU32,
    vad_voice_sample_index: AtomicU64,
    vad_preroll_frames: AtomicU32,
}

impl Default for AtomicSnapshot {
    fn default() -> Self {
        Self {
            raw_receiver_keyed: AtomicBool::new(false),
            rf_burst_id: AtomicU64::new(0),
            vad_mode: AtomicU32::new(0),
            vad_voice_active: AtomicBool::new(false),
            vad_score: AtomicU32::new(0),
            vad_voice_sample_index: AtomicU64::new(u64::MAX),
            vad_preroll_frames: AtomicU32::new(0),
            receive_frames: AtomicU64::new(0),
            transmit_frames: AtomicU64::new(0),
            receive_input_peak: AtomicU32::new(0),
            receive_input_rms: AtomicU32::new(0),
            receive_ctcss_decoder_peak: AtomicU32::new(0),
            receive_output_peak: AtomicU32::new(0),
            receive_output_rms: AtomicU32::new(0),
            transmit_program_peak: AtomicU32::new(0),
            transmit_program_rms: AtomicU32::new(0),
            transmit_output_peak: AtomicU32::new(0),
            transmit_output_rms: AtomicU32::new(0),
            receive_input_rails: AtomicU64::new(0),
            receive_output_rails: AtomicU64::new(0),
            transmit_program_rails: AtomicU64::new(0),
            transmit_output_rails: AtomicU64::new(0),
            provider_failures: AtomicU64::new(0),
            carrier: AtomicBool::new(false),
            subaudible: AtomicBool::new(false),
            receiver_keyed: AtomicBool::new(false),
            logical_ptt: AtomicBool::new(false),
            decoded_ctcss: AtomicI32::new(-1),
            dcs_valid: AtomicBool::new(false),
            ring_occupancy: AtomicU32::new(0),
            ring_reserve: AtomicU32::new(0),
            ring_target: AtomicU32::new(0),
            ring_capacity: AtomicU32::new(0),
            ring_ratio: AtomicU64::new(1.0_f64.to_bits()),
            ring_underruns: AtomicU64::new(0),
            ring_overruns: AtomicU64::new(0),
            ring_concealment: AtomicU64::new(0),
        }
    }
}

struct EventQueue {
    storage: Box<[UnsafeCell<Event>; EVENT_CAPACITY]>,
    write: AtomicU64,
    read: AtomicU64,
    drops: AtomicU64,
}

// SAFETY: the single producer writes only the unpublished write slot; the
// single consumer reads only the published read slot.  Release/acquire index
// publication transfers ownership of each slot without a lock.
unsafe impl Sync for EventQueue {}

impl EventQueue {
    fn new() -> Self {
        Self {
            storage: Box::new(std::array::from_fn(|_| UnsafeCell::new(Event::default()))),
            write: AtomicU64::new(0),
            read: AtomicU64::new(0),
            drops: AtomicU64::new(0),
        }
    }

    fn push(&self, event: Event) {
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        if write.wrapping_sub(read) >= EVENT_CAPACITY as u64 {
            self.drops.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let slot = write as usize % EVENT_CAPACITY;
        // SAFETY: only this queue's producer owns the unpublished write slot.
        unsafe { *self.storage[slot].get() = event };
        self.write.store(write.wrapping_add(1), Ordering::Release);
    }

    fn pop(&self, output: &mut Event) -> bool {
        let read = self.read.load(Ordering::Relaxed);
        let write = self.write.load(Ordering::Acquire);
        if read == write {
            return false;
        }
        let slot = read as usize % EVENT_CAPACITY;
        // SAFETY: acquire observed publication and only the consumer owns this slot.
        *output = unsafe { *self.storage[slot].get() };
        self.read.store(read.wrapping_add(1), Ordering::Release);
        true
    }
}

/// Opaque whole-engine runtime generation.
#[repr(C)]
pub(crate) struct Session {
    profile: Option<crate::profile::ValidatedProfile>,
    generation_id: u64,
    maximum_frames: [u32; 2],
    program_ring: ProgramRingPort,
    receive: UnsafeCell<ReceiveWorker>,
    transmit: UnsafeCell<TransmitWorker>,
    receive_busy: AtomicBool,
    transmit_busy: AtomicBool,
    warmed: AtomicBool,
    shared: SharedState,
    snapshot: AtomicSnapshot,
    receive_events: EventQueue,
    transmit_events: EventQueue,
}

/// Control-owned candidate storage for one receive/transmit update.
pub(crate) struct SessionUpdate {
    candidate: Box<Session>,
    receive_applied: AtomicBool,
    transmit_applied: AtomicBool,
}

/// Prepare internal candidate storage without calling any borrowed processor.
/// New processors must already be warmed by their owner; reused live ports
/// must never be warmed concurrently with the audio owner.
pub(crate) unsafe extern "C" fn prepare_update(
    config: *const SessionConfig,
    ports: *const SessionPorts,
    output: *mut *mut SessionUpdate,
) -> c_int {
    if output.is_null() {
        return INVALID_ARGUMENT;
    }
    unsafe { output.write(ptr::null_mut()) };
    let Some(ports) = (unsafe { ports.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    if ports.struct_size < size_of::<SessionPorts>() as u32
        || !ports.program_ring.context.is_null()
        || ports.program_ring.render_f32.is_some()
        || ports.program_ring.warm.is_some()
    {
        return INVALID_ARGUMENT;
    }
    let mut candidate = ptr::null_mut();
    let result = unsafe { create(config, ports, &mut candidate) };
    if result != OK {
        return result;
    }
    let candidate = unsafe { Box::from_raw(candidate) };
    let update = Box::new(SessionUpdate {
        candidate,
        receive_applied: AtomicBool::new(false),
        transmit_applied: AtomicBool::new(false),
    });
    unsafe { output.write(Box::into_raw(update)) };
    OK
}

/// Apply once on the serial receive owner, preserving unchanged decoder state.
/// All swaps retain displaced allocations in the control-owned update.
pub(crate) unsafe extern "C" fn apply_receive_update(
    session: *mut Session,
    update: *mut SessionUpdate,
) -> c_int {
    let (Some(session), Some(update)) = (unsafe { session.as_ref() }, unsafe { update.as_ref() })
    else {
        return INVALID_ARGUMENT;
    };
    if session.maximum_frames != update.candidate.maximum_frames
        || session.profile != update.candidate.profile
    {
        return UNSUPPORTED;
    }
    let _live = match enter(&session.receive_busy) {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    let _candidate = match enter(&update.candidate.receive_busy) {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    if update.receive_applied.load(Ordering::Relaxed) {
        return INVALID_ARGUMENT;
    }
    let live = unsafe { &mut *session.receive.get() };
    let next = unsafe { &mut *update.candidate.receive.get() };
    let old = live.config;
    let new = next.config;
    if old.noise_filter_profile == new.noise_filter_profile
        && old.ctcss_enabled == new.ctcss_enabled
        && old.ctcss_tone_mask == new.ctcss_tone_mask
        && old.ctcss_relax == new.ctcss_relax
        && old.dcs_enabled == new.dcs_enabled
        && old.dcs_code == new.dcs_code
        && old.dcs_inverted == new.dcs_inverted
        && live.qualification.carrier_source == next.qualification.carrier_source
        && (old.ctcss_tone_mask.count_ones() != 1
            || (live.qualification.subaudible_source == next.qualification.subaudible_source
                && live.receive_channel == next.receive_channel))
    {
        live.detector.update_controls_from(&next.detector);
    } else {
        std::mem::swap(&mut live.detector, &mut next.detector);
    }
    if !live.vad.settings_equal(&next.vad) {
        next.vad.inherit_burst_id(&live.vad);
        std::mem::swap(&mut live.vad, &mut next.vad);
        live.vad_needs_reset = false;
        live.delay_valid = 0;
        live.delay_index = 0;
    } else if live.qualification != next.qualification
        || live.receive_channel != next.receive_channel
        || (live.input_gain == 0.0) != (next.input_gain == 0.0)
        || live.config.vad_external_delay != next.config.vad_external_delay
    {
        live.vad_needs_reset = true;
    }
    if live.delay.len() != next.delay.len() || (old.vad_mode == 0) != (new.vad_mode == 0) {
        std::mem::swap(&mut live.delay, &mut next.delay);
        live.delay_index = 0;
        live.delay_valid = 0;
    }
    live.vad_mode = next.vad_mode;
    live.ports = next.ports;
    live.config = new;
    live.qualification = next.qualification;
    live.cpu_saver_enabled = next.cpu_saver_enabled;
    live.per_sample_noise_gate = next.per_sample_noise_gate;
    live.ctcss_enabled = next.ctcss_enabled;
    live.dcs_enabled = next.dcs_enabled;
    live.receive_channel = next.receive_channel;
    live.input_gain = next.input_gain;
    live.publication_interval_frames = next.publication_interval_frames;
    live.next_publication_frame = live
        .sample_index
        .saturating_add(next.publication_interval_frames);
    update.receive_applied.store(true, Ordering::Release);
    OK
}

/// Apply a prepared update on the transmit owner.
pub(crate) unsafe extern "C" fn apply_transmit_update(
    session: *mut Session,
    update: *mut SessionUpdate,
) -> c_int {
    let (Some(session), Some(update)) = (unsafe { session.as_ref() }, unsafe { update.as_ref() })
    else {
        return INVALID_ARGUMENT;
    };
    if session.maximum_frames != update.candidate.maximum_frames
        || session.profile != update.candidate.profile
    {
        return UNSUPPORTED;
    }
    let _live = match enter(&session.transmit_busy) {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    let _candidate = match enter(&update.candidate.transmit_busy) {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    if update.transmit_applied.load(Ordering::Relaxed) {
        return INVALID_ARGUMENT;
    }
    let live = unsafe { &mut *session.transmit.get() };
    let next = unsafe { &mut *update.candidate.transmit.get() };
    if let Err(error) = live.dcs.update_config_from(&next.dcs) {
        return error;
    }
    live.ports = next.ports;
    live.signaling.update_config_from(&next.signaling);
    live.programme_delay.update_from(&mut next.programme_delay);
    live.ctcss_peak = next.ctcss_peak;
    live.dcs_peak = next.dcs_peak;
    live.dcs_enabled = next.dcs_enabled;
    live.output_a_route = next.output_a_route;
    live.output_b_route = next.output_b_route;
    live.output_a_tone_gain = next.output_a_tone_gain;
    live.output_a_tone_bias = next.output_a_tone_bias;
    live.output_b_tone_gain = next.output_b_tone_gain;
    live.output_b_tone_bias = next.output_b_tone_bias;
    live.publication_interval_frames = next.publication_interval_frames;
    live.next_publication_frame = live
        .sample_index
        .saturating_add(next.publication_interval_frames);
    update.transmit_applied.store(true, Ordering::Release);
    OK
}

/// Reclaim candidate storage on the control plane after both owners finish.
pub(crate) unsafe extern "C" fn destroy_update(update: *mut SessionUpdate) {
    if !update.is_null() {
        drop(unsafe { Box::from_raw(update) });
    }
}

// SAFETY: receive and transmit mutable state have independent single-owner
// guards.  Cross-owner state is atomic, and borrowed providers have the same
// ownership split documented by SessionPorts.
unsafe impl Sync for Session {}

struct BusyGuard<'a>(&'a AtomicBool);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn enter(flag: &AtomicBool) -> Result<BusyGuard<'_>, c_int> {
    flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .map(|_| BusyGuard(flag))
        .map_err(|_| BUSY)
}

fn bool32(value: u32) -> Result<bool, c_int> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(INVALID_ARGUMENT),
    }
}

fn q8_gain(value: f32) -> Result<i32, c_int> {
    if !value.is_finite() || value < 0.0 || value > i32::MAX as f32 / 256.0 {
        return Err(INVALID_ARGUMENT);
    }
    Ok((value * 256.0).round() as i32)
}

fn carrier_source(value: u32) -> Result<receive_qualification::CarrierSource, c_int> {
    use receive_qualification::CarrierSource;
    match value {
        0 => Ok(CarrierSource::Ignore),
        1 => Ok(CarrierSource::DspNoise),
        2 => Ok(CarrierSource::DspVox),
        3 => Ok(CarrierSource::Hardware),
        4 => Ok(CarrierSource::HardwareInverted),
        5 => Ok(CarrierSource::Parallel),
        6 => Ok(CarrierSource::ParallelInverted),
        7 => Ok(CarrierSource::External),
        8 => Ok(CarrierSource::Open),
        _ => Err(INVALID_ARGUMENT),
    }
}

fn subaudible_source(value: u32) -> Result<receive_qualification::SubaudibleSource, c_int> {
    use receive_qualification::SubaudibleSource;
    match value {
        0 => Ok(SubaudibleSource::Ignore),
        1 => Ok(SubaudibleSource::Hardware),
        2 => Ok(SubaudibleSource::HardwareInverted),
        3 => Ok(SubaudibleSource::Dsp),
        4 => Ok(SubaudibleSource::Parallel),
        5 => Ok(SubaudibleSource::ParallelInverted),
        6 => Ok(SubaudibleSource::External),
        _ => Err(INVALID_ARGUMENT),
    }
}

fn tone_off_mode(value: u32) -> Result<transmit_signaling::ToneOffMode, c_int> {
    use transmit_signaling::ToneOffMode;
    match value {
        0 => Ok(ToneOffMode::None),
        1 => Ok(ToneOffMode::PhaseShift),
        2 => Ok(ToneOffMode::ToneRemove),
        3 => Ok(ToneOffMode::TailTone),
        _ => Err(INVALID_ARGUMENT),
    }
}

fn receive_config(
    config: &SessionConfig,
) -> Result<
    (
        receive_path::Config<'static>,
        receive_qualification::Config,
        bool,
        bool,
        bool,
    ),
    c_int,
> {
    let rx = config.receive;
    let noise = receive_profiles::noise(rx.noise_filter_profile).ok_or(INVALID_ARGUMENT)?;
    let ctcss = receive_profiles::ctcss(rx.ctcss_tone_mask);
    let ctcss_enabled = bool32(rx.ctcss_enabled)?;
    let dcs_enabled = bool32(rx.dcs_enabled)?;
    let cpu_saver_enabled = bool32(rx.cpu_saver_enabled)?;
    let ctcss_decoder_gain = q8_gain(rx.ctcss_decoder_gain)?;
    let vox_threshold = i16::try_from(rx.vox_threshold).map_err(|_| INVALID_ARGUMENT)?;
    let selected_carrier = carrier_source(config.qualification.carrier_source)?;
    // Transport metadata remains validated at the ABI boundary. It cannot set RF duplex.
    bool32(config.qualification.advanced_transport)?;
    if rx.squelch_open_level > MAX_SIGNED_PCM_LEVEL
        || rx.squelch_hysteresis > MAX_SIGNED_PCM_LEVEL
        || rx.vox_threshold < 0
        || !(0..=i32::from(i16::MAX)).contains(&rx.vox_hang_ms)
        || rx.ctcss_tone_mask & !VALID_CTCSS_TONE_MASK != 0
        || (ctcss_enabled && dcs_enabled)
        || (dcs_enabled && !dcs_client::code_supported(rx.dcs_code)?)
    {
        return Err(INVALID_ARGUMENT);
    }
    let qualification = receive_qualification::Config {
        carrier_source: selected_carrier,
        subaudible_source: subaudible_source(config.qualification.subaudible_source)?,
        subaudible_override: bool32(config.qualification.subaudible_override)?,
        radio_duplex: bool32(config.qualification.radio_duplex)?,
        rx_on_delay_frames: config.qualification.rx_on_delay_blocks,
        tx_off_delay_frames: config.qualification.tx_off_delay_blocks,
    };
    Ok((
        receive_path::Config {
            native_sample_rate_hz: config.native_sample_rate_hz,
            maximum_native_frames: config.maximum_receive_frame_count,
            frontend: receive_path::FrontendConfig {
                baseband_coefficients: receive_profiles::BASEBAND.coefficients,
                baseband_calc_adjust: receive_profiles::BASEBAND.divisor,
                baseband_output_gain: 256,
                noise_coefficients: noise.coefficients,
                noise_divisor: noise.divisor,
                decimate: 6,
                calibration_window: 960,
                open_level: rx.squelch_open_level,
                hysteresis: rx.squelch_hysteresis,
                noise_squelch: selected_carrier == receive_qualification::CarrierSource::DspNoise,
            },
            lsd_filter: receive_path::FilterConfig {
                coefficients: ctcss.coefficients,
                input_gain: 256,
                output_gain: ctcss_decoder_gain,
                calc_adjust: ctcss.divisor,
            },
            hpf_filter: None,
            center_slicer: ctcss_enabled.then_some(receive_path::CenterSlicerConfig {
                limit: 625,
                setpoint: 4_900,
                decay_factor: 5,
                trace: false,
            }),
            deemphasis: None,
            delay: None,
            vox: (selected_carrier == receive_qualification::CarrierSource::DspVox).then_some(
                receive_path::VoxConfig {
                    envelope: receive_path::EnvelopeConfig {
                        decay_factor: 3,
                        threshold: vox_threshold,
                    },
                    hang_time_ms: rx.vox_hang_ms,
                },
            ),
            measurement: None,
            ctcss: ctcss_enabled.then_some(receive_path::CtcssConfig {
                tone_mask: rx.ctcss_tone_mask,
                relax: bool32(rx.ctcss_relax)?,
            }),
            dcs: bool32(rx.dcs_enabled)?.then_some(receive_path::DcsConfig {
                code: rx.dcs_code,
                inverted: bool32(rx.dcs_inverted)?,
            }),
        },
        qualification,
        cpu_saver_enabled,
        ctcss_enabled,
        dcs_enabled,
    ))
}

fn transmit_config(
    config: TransmitConfig,
) -> Result<(transmit_signaling::Config, bool, OutputRoute, OutputRoute), c_int> {
    let ctcss_enabled = bool32(config.ctcss_transmit_enabled)?;
    let dcs_enabled = bool32(config.dcs_transmit_enabled)?;
    let _ = bool32(config.dcs_inverted)?;
    if dcs_enabled && (ctcss_enabled || !dcs_client::code_supported(config.dcs_code)?)
        || !config.ctcss_peak.is_finite()
        || !(0.0..=1.0).contains(&config.ctcss_peak)
        || !config.dcs_peak.is_finite()
        || !(0.0..=1.0).contains(&config.dcs_peak)
    {
        return Err(INVALID_ARGUMENT);
    }
    let signaling = transmit_signaling::Config {
        external_ctcss: false,
        signal_mode: SignalModeConfig {
            hold_ms: 2_500,
            ctcss_tx_enabled: config.ctcss_transmit_enabled,
            default_tx_ctcss_frequency_tenths_hz: config.default_ctcss_frequency_tenths_hz,
            mapped_tx_ctcss_frequency_tenths_hz: config.mapped_ctcss_frequency_tenths_hz,
        },
        dcs_turnoff: DcsTurnoffConfig {
            turnoff_duration_ms: config.dcs_turnoff_duration_ms,
        },
        ctcss_render: CtcssRenderStateConfig {
            turnoff_duration_ms: config.ctcss_turnoff_duration_ms,
            turnoff_phase_shift_degrees: config.ctcss_turnoff_phase_shift_degrees,
            turnoff_tail_tone_hz: config.ctcss_turnoff_tail_tone_hz,
        },
        tx_complete: TxCompleteConfig {
            txrx_blanking_time_ms: config.receiver_blanking_ms,
        },
        tone_off_mode: tone_off_mode(config.tone_off_mode)?,
        dcs_transmit_enabled: dcs_enabled,
        dcs_turnoff_enabled: bool32(config.dcs_turnoff_enabled)?,
        tx_settle_time_ms: config.tx_settle_time_ms,
        tx_cpu_saver_enabled: bool32(config.cpu_saver_enabled)?,
    };
    Ok((
        signaling,
        dcs_enabled,
        OutputRoute::parse(config.output_a_route)?,
        OutputRoute::parse(config.output_b_route)?,
    ))
}

/// Check only the common size prefix before reading a new sized ABI record.
unsafe fn record_fits<T>(record: *const T) -> bool {
    !record.is_null() && unsafe { *record.cast::<u32>() as usize >= size_of::<T>() }
}

/// Validate copied profile data before any provider setup or session mutation.
unsafe fn validated_profile(
    config: *const SessionConfig,
    profile: *const crate::profile::Profile,
    capabilities: *const crate::profile::ProfileCapabilities,
) -> Result<(SessionConfig, crate::profile::ValidatedProfile), c_int> {
    if !unsafe { record_fits(profile) && record_fits(capabilities) } {
        return Err(INVALID_ARGUMENT);
    }
    let config = unsafe { read_session_config(config) }.ok_or(INVALID_ARGUMENT)?;
    let selected = crate::profile::ValidatedProfile::new(
        unsafe { &*profile },
        unsafe { &*capabilities },
        &config,
    )?;
    Ok((selected.configure(config), selected))
}

/// Create a profile-owned session. Borrowed ports retain the ordinary lifetime contract.
pub(crate) unsafe extern "C" fn create_profiled(
    config: *const SessionConfig,
    ports: *const SessionPorts,
    profile: *const crate::profile::Profile,
    capabilities: *const crate::profile::ProfileCapabilities,
    output: *mut *mut Session,
) -> c_int {
    if output.is_null() {
        return INVALID_ARGUMENT;
    }
    unsafe { output.write(ptr::null_mut()) };
    let (config, profile) = match unsafe { validated_profile(config, profile, capabilities) } {
        Ok(value) => value,
        Err(error) => return error,
    };
    let status = unsafe { create(&config, ports, output) };
    if status == OK {
        // Setup has exclusive ownership; no callback can see the session yet.
        unsafe { initialize_profile(&mut **output, profile) };
    }
    status
}

/// Prepare a same-profile update; replacing a source requires a stopped session.
pub(crate) unsafe extern "C" fn prepare_profiled_update(
    session: *const Session,
    config: *const SessionConfig,
    ports: *const SessionPorts,
    profile: *const crate::profile::Profile,
    capabilities: *const crate::profile::ProfileCapabilities,
    output: *mut *mut SessionUpdate,
) -> c_int {
    if output.is_null() {
        return INVALID_ARGUMENT;
    }
    unsafe { output.write(ptr::null_mut()) };
    let Some(session) = (unsafe { session.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    let (config, profile) = match unsafe { validated_profile(config, profile, capabilities) } {
        Ok(value) => value,
        Err(error) => return error,
    };
    if session.profile != Some(profile) {
        return UNSUPPORTED;
    }
    let status = unsafe { prepare_update(&config, ports, output) };
    if status == OK {
        unsafe { initialize_profile(&mut (**output).candidate, profile) };
    }
    status
}

/// Called only before publication; all runtime profile identity remains immutable.
fn initialize_profile(session: &mut Session, profile: crate::profile::ValidatedProfile) {
    session.profile = Some(profile);
    if profile.encode == crate::profile::EXTERNAL {
        session.transmit.get_mut().signaling.use_external_encoder();
    }
}

/// Without a configured RF gate that can close a burst, use speech plus hang.
fn effective_vad_mode(
    config: &ReceiveConfig,
    qualification: &receive_qualification::Config,
) -> u32 {
    use receive_qualification::{CarrierSource, SubaudibleSource};
    let carrier = !matches!(
        qualification.carrier_source,
        CarrierSource::Ignore | CarrierSource::Open
    );
    let tone = !qualification.subaudible_override
        && match qualification.subaudible_source {
            SubaudibleSource::Ignore | SubaudibleSource::Dsp => {
                config.ctcss_enabled != 0 || config.dcs_enabled != 0
            }
            _ => true,
        };
    if config.vad_mode == 1 && !carrier && !tone {
        2
    } else {
        config.vad_mode
    }
}

/// Create and preallocate one runtime with immutable stream geometry and identity.
pub(crate) unsafe extern "C" fn create(
    config: *const SessionConfig,
    ports: *const SessionPorts,
    output: *mut *mut Session,
) -> c_int {
    if config.is_null() || ports.is_null() || output.is_null() {
        return INVALID_ARGUMENT;
    }
    unsafe { output.write(ptr::null_mut()) };
    let Some(config) = (unsafe { read_session_config(config) }) else {
        return INVALID_ARGUMENT;
    };
    let ports = unsafe { &*ports };
    if ports.struct_size < size_of::<SessionPorts>() as u32
        || config.abi_version != ABI_VERSION
        || config.maximum_receive_frame_count == 0
        || config.receive.vad_mode > 2
        || config.receive.vad_hang_ms > 32767
        || config.receive.vad_external_delay > 1
        || (config.receive.vad_external_delay != 0
            && config.receive.native_squelch_delay_frames != 0)
        || (config.receive.vad_mode != 0 && config.maximum_receive_frame_count > 4096)
        || config.maximum_transmit_frame_count == 0
        || config.publication_interval_ms == 0
        || config.receive_channel >= CANONICAL_CHANNELS
        || !config.receive_input_gain.is_finite()
        || config.receive_input_gain < 0.0
        || config.qualification.rx_on_delay_blocks > 3_000
        || config.qualification.tx_off_delay_blocks > 3_000
        || !config.transmit.output_a_tone_gain.is_finite()
        || !config.transmit.output_a_tone_bias.is_finite()
        || !config.transmit.output_b_tone_gain.is_finite()
        || !config.transmit.output_b_tone_bias.is_finite()
    {
        return INVALID_ARGUMENT;
    }
    if config.native_sample_rate_hz != NATIVE_SAMPLE_RATE_HZ
        || config.interleaved_channels != CANONICAL_CHANNELS
    {
        return UNSUPPORTED;
    }
    let (
        receive_config,
        qualification,
        receive_cpu_saver,
        receive_ctcss_enabled,
        receive_dcs_enabled,
    ) = match receive_config(&config) {
        Ok(value) => value,
        Err(error) => return error,
    };
    // Setup above validates the only variable fields; profiles are built-in.
    let mut detector = match receive_path::ReceivePath::new(receive_config) {
        Ok(detector) => detector,
        Err(error) => return error,
    };
    if receive_ctcss_enabled
        && qualification.subaudible_source == receive_qualification::SubaudibleSource::Dsp
    {
        detector.select_single_tone(config.receive.ctcss_tone_mask);
    }
    let (signaling_config, transmit_dcs_enabled, output_a_route, output_b_route) =
        match transmit_config(config.transmit) {
            Ok(value) => value,
            Err(error) => return error,
        };
    let signaling = match TransmitSignaling::new(signaling_config) {
        Ok(value) => value,
        Err(_) => return INVALID_ARGUMENT,
    };
    let publication_frames = u64::from(config.publication_interval_ms) * 48;
    let rx_max = config.maximum_receive_frame_count as usize;
    let vad_mode = effective_vad_mode(&config.receive, &qualification);
    let delay_frames = if vad_mode != 0 && config.receive.vad_external_delay == 0 {
        config
            .receive
            .native_squelch_delay_frames
            .max(VAD_PREROLL_FRAMES)
    } else {
        config.receive.native_squelch_delay_frames
    };
    let vad = match crate::vad::SpeechVad::new(vad_mode, config.receive.vad_hang_ms, rx_max) {
        Ok(vad) => vad,
        Err(error) => return error,
    };
    let tx_max = config.maximum_transmit_frame_count as usize;
    let programme_delay = match crate::transmit_playout::Playout::new(
        config.transmit.tx_settle_time_ms,
        config.tx_settle_grace_ms,
        tx_max,
        output_a_route.requires_ptt() || output_b_route.requires_ptt(),
    ) {
        Ok(delay) => delay,
        Err(_) => return INVALID_ARGUMENT,
    };
    let mut dcs = match dcs_client::Transmit::new() {
        Ok(handle) => handle,
        Err(error) => return error,
    };
    if let Err(error) = dcs.configure(config.transmit.dcs_code, config.transmit.dcs_inverted) {
        return error;
    }
    let ctcss_tx = match ctcss_client::Transmit::new() {
        Ok(handle) => handle,
        Err(error) => return error,
    };
    let processor_ports = Ports {
        receive_deemphasis: ports.receive_deemphasis,
        receive_filter: ports.receive_filter,
        receive_ctcss_notch: ports.receive_ctcss_notch,
        receive_noise_reduction: ports.receive_noise_reduction,
        receive_dynamics: ports.receive_dynamics,
        transmit_program: ports.transmit_program,
        transmit_dcs_normal_filter: ports.transmit_dcs_normal_filter,
        transmit_dcs_turnoff_filter: ports.transmit_dcs_turnoff_filter,
        receive_ctcss_tail_notch: ports.receive_ctcss_tail_notch,
    };
    let session = Box::new(Session {
        profile: None,
        generation_id: config.generation_id,
        maximum_frames: [
            config.maximum_receive_frame_count,
            config.maximum_transmit_frame_count,
        ],
        program_ring: ports.program_ring,
        receive: UnsafeCell::new(ReceiveWorker {
            ports: processor_ports,
            config: config.receive,
            detector,
            vad,
            vad_needs_reset: false,
            qualification,
            qualification_state: receive_qualification::State::default(),
            cpu_saver_enabled: receive_cpu_saver,
            cpu_saver_state: crate::RxCpuSaverState::default(),
            per_sample_noise_gate: matches!(
                qualification.carrier_source,
                receive_qualification::CarrierSource::DspNoise
            ),
            ctcss_enabled: receive_ctcss_enabled,
            dcs_enabled: receive_dcs_enabled,
            receive_channel: config.receive_channel as usize,
            input_gain: config.receive_input_gain,
            maximum_frames: rx_max,
            publication_interval_frames: publication_frames,
            next_publication_frame: publication_frames,
            sample_index: 0,
            previous_carrier: false,
            previous_subaudible: false,
            previous_keyed: false,
            previous_ctcss: -1,
            previous_dcs: false,
            input_mono: vec![0.0; rx_max],
            delay: vec![0.0; delay_frames as usize],
            delay_index: 0,
            delay_valid: 0,
            vad_mode,
            work_a: vec![0.0; rx_max],
            work_b: vec![0.0; rx_max],
            work_c: vec![0.0; rx_max],
        }),
        transmit: UnsafeCell::new(TransmitWorker {
            ports: processor_ports,
            signaling,
            programme_delay,
            maximum_frames: tx_max,
            publication_interval_frames: publication_frames,
            next_publication_frame: publication_frames,
            sample_index: 0,
            ctcss_peak: config.transmit.ctcss_peak,
            dcs_peak: config.transmit.dcs_peak,
            dcs_enabled: transmit_dcs_enabled,
            output_a_route,
            output_b_route,
            output_a_tone_gain: config.transmit.output_a_tone_gain,
            output_a_tone_bias: config.transmit.output_a_tone_bias,
            output_b_tone_gain: config.transmit.output_b_tone_gain,
            output_b_tone_bias: config.transmit.output_b_tone_bias,
            output_voice_gain: [1.0; 2],
            ctcss_tx,
            dcs,
            test_tone: calibrated_test_tone::State::default(),
            program: vec![0.0; tx_max],
            processed: vec![0.0; tx_max],
            ctcss: vec![0.0; tx_max],
            dcs_normal_raw: vec![0.0; tx_max],
            dcs_normal_filtered: vec![0.0; tx_max],
            dcs_turnoff_raw: vec![0.0; tx_max],
            dcs_turnoff_filtered: vec![0.0; tx_max],
            active: vec![0; tx_max],
        }),
        receive_busy: AtomicBool::new(false),
        transmit_busy: AtomicBool::new(false),
        warmed: AtomicBool::new(false),
        shared: SharedState {
            logical_ptt: AtomicBool::new(false),
            receiver_blanking_ms: AtomicI32::new(0),
        },
        snapshot: AtomicSnapshot::default(),
        receive_events: EventQueue::new(),
        transmit_events: EventQueue::new(),
    });
    unsafe { output.write(Box::into_raw(session)) };
    OK
}

unsafe fn run_processor(
    port: ProcessorPort,
    input: &[f32],
    output: &mut [f32],
) -> Result<(), c_int> {
    if let Some(process) = port.process_f32 {
        let result = unsafe {
            process(
                port.context,
                input.as_ptr(),
                output.as_mut_ptr(),
                input.len() as u32,
            )
        };
        if result != 0 {
            output.fill(0.0);
            return Err(PROVIDER_FAILED);
        }
    } else {
        output.copy_from_slice(input);
    }
    if output.iter().any(|sample| !sample.is_finite()) {
        output.fill(0.0);
        return Err(PROVIDER_FAILED);
    }
    Ok(())
}

unsafe fn warm_port(port: ProcessorPort, frames: u32) -> Result<(), c_int> {
    if let Some(warm) = port.warm {
        let result = unsafe { warm(port.context, frames) };
        if result != 0 {
            return Err(PROVIDER_FAILED);
        }
    }
    Ok(())
}

unsafe fn bypass_port(port: ProcessorPort, frames: u32) -> Result<(), c_int> {
    if let Some(bypass) = port.bypass {
        if unsafe { bypass(port.context, frames) } != 0 {
            return Err(PROVIDER_FAILED);
        }
    }
    Ok(())
}

unsafe fn run_optional_processor(
    port: ProcessorPort,
    input: &[f32],
    output: &mut [f32],
) -> Result<(), c_int> {
    if port.process_f32.is_some() {
        return unsafe { run_processor(port, input, output) };
    }
    unsafe { bypass_port(port, input.len() as u32) }?;
    output.copy_from_slice(input);
    Ok(())
}

unsafe fn run_receive_filters(
    ports: &Ports,
    decoded_ctcss: i16,
    tail_tone_active: bool,
    input: &[f32],
    filtered: &mut [f32],
    notched: &mut [f32],
) -> Result<bool, c_int> {
    unsafe { run_processor(ports.receive_filter, input, filtered) }?;
    let notch = tail_tone_active
        .then_some(ports.receive_ctcss_tail_notch)
        .or_else(|| {
            usize::try_from(decoded_ctcss)
                .ok()
                .and_then(|index| ports.receive_ctcss_notch.get(index))
                .copied()
        })
        .filter(|port| port.process_f32.is_some());
    let Some(port) = notch else {
        return Ok(false);
    };
    unsafe { run_processor(port, filtered, notched) }?;
    Ok(true)
}

/// Exercise each prepared external processor before audio starts.
pub(crate) unsafe extern "C" fn warm(session: *mut Session) -> c_int {
    let Some(session) = (unsafe { session.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    if session.warmed.load(Ordering::Acquire) {
        return OK;
    }
    let _rx = match enter(&session.receive_busy) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let _tx = match enter(&session.transmit_busy) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let rx_frames = unsafe { (*session.receive.get()).maximum_frames as u32 };
    let tx_frames = unsafe { (*session.transmit.get()).maximum_frames as u32 };
    let receive = unsafe { &mut *session.receive.get() };
    receive.input_mono.fill(0.0);
    for port in [
        receive.ports.receive_deemphasis,
        receive.ports.receive_filter,
        receive.ports.receive_noise_reduction,
        receive.ports.receive_dynamics,
    ] {
        if unsafe { warm_port(port, rx_frames) }.is_err()
            || unsafe {
                run_processor(
                    port,
                    &receive.input_mono[..rx_frames as usize],
                    &mut receive.work_a[..rx_frames as usize],
                )
            }
            .is_err()
        {
            return PROVIDER_FAILED;
        }
        receive
            .input_mono
            .copy_from_slice(&receive.work_a[..rx_frames as usize]);
    }
    receive.input_mono.fill(0.0);
    for port in receive
        .ports
        .receive_ctcss_notch
        .into_iter()
        .chain([receive.ports.receive_ctcss_tail_notch])
    {
        if port.process_f32.is_some()
            && (unsafe { warm_port(port, rx_frames) }.is_err()
                || unsafe {
                    run_processor(
                        port,
                        &receive.input_mono[..rx_frames as usize],
                        &mut receive.work_a[..rx_frames as usize],
                    )
                }
                .is_err())
        {
            return PROVIDER_FAILED;
        }
    }
    let transmit = unsafe { &mut *session.transmit.get() };
    transmit.program.fill(0.0);
    for port in [
        transmit.ports.transmit_program,
        transmit.ports.transmit_dcs_normal_filter,
        transmit.ports.transmit_dcs_turnoff_filter,
    ] {
        if unsafe { warm_port(port, tx_frames) }.is_err()
            || unsafe {
                run_processor(
                    port,
                    &transmit.program[..tx_frames as usize],
                    &mut transmit.processed[..tx_frames as usize],
                )
            }
            .is_err()
        {
            return PROVIDER_FAILED;
        }
        transmit
            .program
            .copy_from_slice(&transmit.processed[..tx_frames as usize]);
    }
    if let Some(warm_ring) = session.program_ring.warm {
        if unsafe { warm_ring(session.program_ring.context, tx_frames) } != 0 {
            return PROVIDER_FAILED;
        }
    }
    session.warmed.store(true, Ordering::Release);
    OK
}

fn measure(samples: &[f32]) -> (f32, f32, u64) {
    let mut peak = 0.0_f32;
    let mut power = 0.0_f64;
    let mut rails = 0_u64;
    for &sample in samples {
        let magnitude = sample.abs();
        peak = peak.max(magnitude);
        power += f64::from(sample) * f64::from(sample);
        rails += u64::from(sample >= i16::MAX as f32 / 32_768.0 || sample <= -1.0);
    }
    let rms = if samples.is_empty() {
        0.0
    } else {
        (power / samples.len() as f64).sqrt() as f32
    };
    (peak, rms, rails)
}

fn measure_channel(samples: &[f32], channel: usize) -> (f32, f32, u64) {
    let mut peak = 0.0_f32;
    let mut power = 0.0_f64;
    let mut rails = 0_u64;
    let mut count = 0_u64;
    for sample in samples
        .iter()
        .skip(channel)
        .step_by(CANONICAL_CHANNELS as usize)
    {
        peak = peak.max(sample.abs());
        power += f64::from(*sample) * f64::from(*sample);
        rails += u64::from(*sample >= i16::MAX as f32 / 32_768.0 || *sample <= -1.0);
        count += 1;
    }
    let rms = if count == 0 {
        0.0
    } else {
        (power / count as f64).sqrt() as f32
    };
    (peak, rms, rails)
}

fn publication_due(sample_index: u64, next: &mut u64, interval: u64) -> bool {
    if sample_index < *next {
        return false;
    }
    while *next <= sample_index {
        *next = next.saturating_add(interval);
    }
    true
}

fn push_edge(
    queue: &EventQueue,
    generation_id: u64,
    sample_index: u64,
    kind: EventKind,
    value: i32,
) {
    queue.push(Event {
        generation_id,
        sample_index,
        kind: kind as u32,
        value,
    });
}

fn provider_failure(session: &Session, receive: bool, sample_index: u64) {
    session
        .snapshot
        .provider_failures
        .fetch_add(1, Ordering::Relaxed);
    let queue = if receive {
        &session.receive_events
    } else {
        &session.transmit_events
    };
    push_edge(
        queue,
        session.generation_id,
        sample_index,
        EventKind::ProviderFailure,
        1,
    );
}

/// Schedule fresh speech analysis and discard delayed PCM after an RX provider failure.
fn receive_provider_failure(session: &Session, worker: &mut ReceiveWorker) -> c_int {
    if worker.vad_mode != 0 {
        worker.vad_needs_reset = true;
        worker.delay_valid = 0;
        worker.delay_index = 0;
    }
    provider_failure(session, true, worker.sample_index);
    PROVIDER_FAILED
}

/// Consume exactly one variable-size native capture span.
pub(crate) unsafe extern "C" fn receive(
    session: *mut Session,
    input: *const f32,
    output: *mut f32,
    frame_count: u32,
    controls: *const ReceiveInput,
    result: *mut ReceiveResult,
) -> c_int {
    let Some(current) = (unsafe { session.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    if current.profile.is_some() {
        return UNSUPPORTED;
    }
    unsafe { receive_inner(current, input, output, frame_count, controls, result, true) }
}

/// Resolve valid normalized hardware snapshots, then run the same RX pipeline.
pub(crate) unsafe extern "C" fn receive_profiled(
    session: *mut Session,
    input: *const f32,
    output: *mut f32,
    frame_count: u32,
    controls: *const ProfileReceiveInput,
    result: *mut ProfileReceiveResult,
) -> c_int {
    let Some(current) = (unsafe { session.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    let Some(profile) = current.profile else {
        return UNSUPPORTED;
    };
    if !unsafe { record_fits(controls) && record_fits(result) } {
        return INVALID_ARGUMENT;
    }
    let controls = unsafe { *controls };
    if [
        controls.hardware_cor,
        controls.hardware_cor_valid,
        controls.external_ctcss,
        controls.external_ctcss_valid,
    ]
    .iter()
    .any(|value| *value > 1)
    {
        return INVALID_ARGUMENT;
    }
    let normalized = ReceiveInput {
        hardware_carrier: controls.hardware_cor & controls.hardware_cor_valid,
        hardware_subaudible: controls.external_ctcss & controls.external_ctcss_valid,
        ..controls.controls
    };
    let valid = profile.snapshots_valid(
        controls.hardware_cor_valid != 0,
        controls.external_ctcss_valid != 0,
    );
    let mut received = ReceiveResult::default();
    let status = unsafe {
        receive_inner(
            current,
            input,
            output,
            frame_count,
            &normalized,
            &mut received,
            valid,
        )
    };
    if status == OK {
        unsafe {
            result.write(ProfileReceiveResult {
                struct_size: size_of::<ProfileReceiveResult>() as u32,
                result: received,
                external_ctcss: controls.external_ctcss,
                external_ctcss_valid: controls.external_ctcss_valid,
            })
        };
    }
    status
}

/// Both ABI receive entry points share one serial sample-clocked implementation.
unsafe fn receive_inner(
    session: &Session,
    input: *const f32,
    output: *mut f32,
    frame_count: u32,
    controls: *const ReceiveInput,
    result: *mut ReceiveResult,
    snapshots_valid: bool,
) -> c_int {
    if output.is_null() || result.is_null() || frame_count == 0 {
        return INVALID_ARGUMENT;
    }
    unsafe { ptr::write_bytes(output, 0, frame_count as usize) };
    if input.is_null() || controls.is_null() {
        return INVALID_ARGUMENT;
    }
    if !session.warmed.load(Ordering::Acquire) {
        return NOT_READY;
    }
    let _busy = match enter(&session.receive_busy) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let worker = unsafe { &mut *session.receive.get() };
    let count = frame_count as usize;
    if count > worker.maximum_frames {
        return FRAME_COUNT_EXCEEDED;
    }
    let input = unsafe { slice::from_raw_parts(input, count * 2) };
    if input.iter().any(|sample| !sample.is_finite()) {
        return INVALID_ARGUMENT;
    }
    let (input_peak, input_rms, input_rails) = measure_channel(input, worker.receive_channel);
    let controls = unsafe { *controls };
    let external_tone_selected =
        worker.qualification.subaudible_source == receive_qualification::SubaudibleSource::External;
    // Inputs may remain wired across a live transition to DSP or disabled decode.
    // Only the selected qualifier consumes their freshness; other defined flags stay independent.
    let allowed = RECEIVE_TONE_OVERRIDE
        | RECEIVE_EXTERNAL_COR_VALID
        | RECEIVE_EXTERNAL_COR_PRESENT
        | RECEIVE_EXTERNAL_TONE_VALID
        | RECEIVE_EXTERNAL_TONE_PRESENT;
    if controls.subaudible_override & !allowed != 0 {
        return INVALID_ARGUMENT;
    }
    let external_cor = (controls.subaudible_override & RECEIVE_EXTERNAL_COR_VALID != 0)
        .then_some(controls.subaudible_override & RECEIVE_EXTERNAL_COR_PRESENT != 0);
    let external_tone = (controls.subaudible_override & RECEIVE_EXTERNAL_TONE_VALID != 0)
        .then_some(controls.subaudible_override & RECEIVE_EXTERNAL_TONE_PRESENT != 0);
    let snapshots_valid = snapshots_valid
        && (!external_tone_selected || external_tone.is_some())
        && (worker.qualification.carrier_source != receive_qualification::CarrierSource::External
            || external_cor.is_some());
    let duration = session
        .shared
        .receiver_blanking_ms
        .swap(0, Ordering::AcqRel);
    if duration > 0 {
        worker.detector.arm_receive_blanking(duration);
    }
    let mut qualification = worker.qualification;
    if worker.vad_mode != 0 {
        if qualification.carrier_source == receive_qualification::CarrierSource::Ignore {
            qualification.carrier_source = receive_qualification::CarrierSource::Open;
        }
        if !snapshots_valid || worker.input_gain == 0.0 {
            qualification.carrier_source = receive_qualification::CarrierSource::Ignore;
        }
    }
    let tx_ptt = session.shared.logical_ptt.load(Ordering::Acquire);
    // Do not let our own RF seed single-tone evidence carried into the next RX burst.
    let ctcss_carrier = if worker.detector.has_single_tone()
        && (!snapshots_valid || qualification.transmit_inhibits_receive(tx_ptt))
    {
        Some(false)
    } else {
        receive_qualification::external_carrier(
            qualification.carrier_source,
            controls.hardware_carrier != 0,
            controls.parallel_carrier != 0,
            external_cor,
        )
    };
    // Count and finite PCM were checked above; detector state is session-owned.
    let detected = worker
        .detector
        .process_with_carrier(input, ctcss_carrier)
        .expect("validated session receiver span");
    let signal_mode = if worker.dcs_enabled {
        receive_qualification::SignalMode::Dcs
    } else if worker.ctcss_enabled {
        receive_qualification::SignalMode::Ctcss
    } else {
        receive_qualification::SignalMode::None
    };
    qualification.subaudible_override |= controls.subaudible_override & RECEIVE_TONE_OVERRIDE != 0;
    if !snapshots_valid {
        qualification.carrier_source = receive_qualification::CarrierSource::Ignore;
        qualification.subaudible_override = false;
    }
    let mut qualified = receive_qualification::advance(
        &qualification,
        &receive_qualification::Inputs {
            external_carrier: external_cor,
            external_subaudible: external_tone,
            hardware_carrier: controls.hardware_carrier != 0,
            parallel_carrier: controls.parallel_carrier != 0,
            dsp_carrier: detected.carrier_detect,
            hardware_subaudible: controls.hardware_subaudible != 0,
            parallel_subaudible: controls.parallel_subaudible != 0,
            dcs_receive_enabled: worker.dcs_enabled,
            dcs_valid: detected.dcs_valid,
            ctcss_receive_enabled: worker.ctcss_enabled,
            ctcss_decoder_available: true,
            ctcss_decoded: detected.ctcss_decoded >= 0,
            signal_mode,
            tx_ptt_out: tx_ptt,
            txrx_blanking_active: detected.blanked_native_frames != 0,
        },
        frame_count,
        &mut worker.qualification_state,
    );
    rx_cpu_saver::advance(
        &crate::RxCpuSaverInput {
            enabled: u32::from(worker.cpu_saver_enabled),
            carrier_detect: u32::from(qualified.carrier_active),
            signal_mode_null: u32::from(signal_mode == receive_qualification::SignalMode::None),
            tx_ptt_in: 0,
            tx_ptt_out: u32::from(tx_ptt),
        },
        &mut worker.cpu_saver_state,
    )
    .expect("session CPU-saver inputs and state are boolean");
    worker
        .detector
        .set_voice_processing_active(worker.cpu_saver_state.halted == 0);

    let raw_receiver_keyed = qualified.rx_keyed;
    let mut speech = crate::vad::Decision::default();
    if worker.vad_mode == 0 {
        for (index, sample) in worker.input_mono[..count].iter_mut().enumerate() {
            let captured = input[index * 2 + worker.receive_channel];
            if worker.delay.is_empty() {
                *sample = captured;
            } else {
                *sample = worker.delay[worker.delay_index];
                worker.delay[worker.delay_index] = captured;
                worker.delay_index += 1;
                if worker.delay_index == worker.delay.len() {
                    worker.delay_index = 0;
                }
            }
        }
        if unsafe {
            run_processor(
                worker.ports.receive_deemphasis,
                &worker.input_mono[..count],
                &mut worker.work_a[..count],
            )
        }
        .is_err()
        {
            return receive_provider_failure(session, worker);
        }
        if worker.per_sample_noise_gate {
            for (sample, gate) in worker.work_a[..count]
                .iter_mut()
                .zip(worker.detector.carrier_gates())
            {
                if *gate == 0 {
                    *sample = 0.0;
                }
            }
        } else if !qualified.carrier_active {
            worker.work_a[..count].fill(0.0);
        }
        for sample in &mut worker.work_a[..count] {
            *sample *= worker.input_gain;
        }
    } else {
        if worker.vad_needs_reset {
            if worker.vad.reset().is_err() {
                return receive_provider_failure(session, worker);
            }
            worker.vad_needs_reset = false;
            worker.delay_valid = 0;
            worker.delay_index = 0;
        }
        for (index, sample) in worker.input_mono[..count].iter_mut().enumerate() {
            *sample = input[index * 2 + worker.receive_channel];
        }
        if unsafe {
            run_processor(
                worker.ports.receive_deemphasis,
                &worker.input_mono[..count],
                &mut worker.work_a[..count],
            )
        }
        .is_err()
        {
            return receive_provider_failure(session, worker);
        }
        if worker.per_sample_noise_gate {
            for (sample, gate) in worker.work_a[..count]
                .iter_mut()
                .zip(worker.detector.carrier_gates())
            {
                if *gate == 0 {
                    *sample = 0.0;
                }
            }
        } else if !qualified.carrier_active {
            worker.work_a[..count].fill(0.0);
        }
        speech = match worker.vad.process(
            &worker.work_a[..count],
            raw_receiver_keyed,
            worker.sample_index,
        ) {
            Ok(decision) => decision,
            Err(_) => {
                return receive_provider_failure(session, worker);
            }
        };
        if !raw_receiver_keyed {
            worker.delay_valid = 0;
            worker.delay_index = 0;
        }
        for sample in &mut worker.work_a[..count] {
            let captured = if raw_receiver_keyed { *sample } else { 0.0 };
            if worker.delay.is_empty() {
                *sample = captured;
            } else {
                let valid = worker.delay_valid == worker.delay.len();
                let delayed = worker.delay[worker.delay_index];
                worker.delay[worker.delay_index] = captured;
                worker.delay_index = (worker.delay_index + 1) % worker.delay.len();
                if raw_receiver_keyed {
                    worker.delay_valid = (worker.delay_valid + 1).min(worker.delay.len());
                }
                *sample = if valid { delayed } else { 0.0 };
            }
            *sample *= worker.input_gain;
        }
        qualified.rx_keyed = raw_receiver_keyed && speech.admitted;
        if worker.config.vad_external_delay == 0 && !qualified.rx_keyed {
            worker.work_a[..count].fill(0.0);
        }
    }
    let notched = match unsafe {
        run_receive_filters(
            &worker.ports,
            detected.ctcss_decoded,
            detected.ctcss_tail_tone_active,
            &worker.work_a[..count],
            &mut worker.work_b[..count],
            &mut worker.work_c[..count],
        )
    } {
        Ok(value) => value,
        Err(_) => {
            return receive_provider_failure(session, worker);
        }
    };
    if worker.cpu_saver_enabled && !raw_receiver_keyed {
        if unsafe { bypass_port(worker.ports.receive_noise_reduction, frame_count) }.is_err() {
            return receive_provider_failure(session, worker);
        }
        if notched {
            worker.work_b[..count].copy_from_slice(&worker.work_c[..count]);
        }
    } else {
        let noise_result = if notched {
            unsafe {
                run_optional_processor(
                    worker.ports.receive_noise_reduction,
                    &worker.work_c[..count],
                    &mut worker.work_a[..count],
                )
            }
        } else {
            unsafe {
                run_optional_processor(
                    worker.ports.receive_noise_reduction,
                    &worker.work_b[..count],
                    &mut worker.work_a[..count],
                )
            }
        };
        if noise_result.is_err() {
            return receive_provider_failure(session, worker);
        }
        if unsafe {
            run_processor(
                worker.ports.receive_dynamics,
                &worker.work_a[..count],
                &mut worker.work_b[..count],
            )
        }
        .is_err()
        {
            return receive_provider_failure(session, worker);
        }
    }
    if qualification.transmit_inhibits_receive(tx_ptt) {
        // Per-sample DSP noise gating and filter tails cannot leak past the duplex gate.
        worker.work_b[..count].fill(0.0);
    }
    unsafe { ptr::copy_nonoverlapping(worker.work_b.as_ptr(), output, count) };

    let first_sample = worker.sample_index;
    worker.sample_index = worker.sample_index.saturating_add(u64::from(frame_count));
    let due = publication_due(
        worker.sample_index,
        &mut worker.next_publication_frame,
        worker.publication_interval_frames,
    );
    let (output_peak, output_rms, output_rails) = measure(&worker.work_b[..count]);
    let decoded = i32::from(detected.ctcss_decoded);
    for (changed, kind, value) in [
        (
            worker.previous_carrier != qualified.carrier_active,
            EventKind::Carrier,
            i32::from(qualified.carrier_active),
        ),
        (
            worker.previous_subaudible != qualified.subaudible_active,
            EventKind::Subaudible,
            i32::from(qualified.subaudible_active),
        ),
        (
            worker.previous_keyed != qualified.rx_keyed,
            EventKind::ReceiverKeyed,
            i32::from(qualified.rx_keyed),
        ),
        (
            worker.previous_ctcss != decoded,
            EventKind::CtcssDecode,
            decoded,
        ),
        (
            worker.previous_dcs != detected.dcs_valid,
            EventKind::DcsDecode,
            i32::from(detected.dcs_valid),
        ),
    ] {
        if changed {
            push_edge(
                &session.receive_events,
                session.generation_id,
                worker.sample_index,
                kind,
                value,
            );
        }
    }
    worker.previous_carrier = qualified.carrier_active;
    worker.previous_subaudible = qualified.subaudible_active;
    worker.previous_keyed = qualified.rx_keyed;
    worker.previous_ctcss = decoded;
    worker.previous_dcs = detected.dcs_valid;
    session
        .snapshot
        .receive_frames
        .store(worker.sample_index, Ordering::Relaxed);
    session
        .snapshot
        .receive_input_peak
        .store(input_peak.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .receive_input_rms
        .store(input_rms.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .receive_ctcss_decoder_peak
        .store(detected.ctcss_decoder_peak.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .receive_output_peak
        .store(output_peak.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .receive_output_rms
        .store(output_rms.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .receive_input_rails
        .fetch_add(input_rails, Ordering::Relaxed);
    session
        .snapshot
        .receive_output_rails
        .fetch_add(output_rails, Ordering::Relaxed);
    session
        .snapshot
        .raw_receiver_keyed
        .store(raw_receiver_keyed, Ordering::Relaxed);
    session
        .snapshot
        .rf_burst_id
        .store(speech.rf_burst_id, Ordering::Relaxed);
    session
        .snapshot
        .vad_mode
        .store(worker.vad_mode, Ordering::Relaxed);
    session
        .snapshot
        .vad_voice_active
        .store(speech.voice_active, Ordering::Relaxed);
    session
        .snapshot
        .vad_score
        .store(speech.score.to_bits(), Ordering::Relaxed);
    session.snapshot.vad_voice_sample_index.store(
        speech.last_voice_sample_index.unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    session.snapshot.vad_preroll_frames.store(
        if worker.vad_mode == 0 {
            0
        } else {
            VAD_PREROLL_FRAMES
        },
        Ordering::Relaxed,
    );
    session
        .snapshot
        .carrier
        .store(qualified.carrier_active, Ordering::Relaxed);
    session
        .snapshot
        .subaudible
        .store(qualified.subaudible_active, Ordering::Relaxed);
    session
        .snapshot
        .receiver_keyed
        .store(qualified.rx_keyed, Ordering::Relaxed);
    session
        .snapshot
        .decoded_ctcss
        .store(decoded, Ordering::Relaxed);
    session
        .snapshot
        .dcs_valid
        .store(detected.dcs_valid, Ordering::Release);
    unsafe {
        result.write(ReceiveResult {
            raw_receiver_keyed: u32::from(raw_receiver_keyed),
            rf_burst_id: speech.rf_burst_id,
            vad_mode: worker.vad_mode,
            vad_voice_active: u32::from(speech.voice_active),
            vad_score: speech.score,
            vad_voice_sample_index: speech.last_voice_sample_index.unwrap_or(u64::MAX),
            vad_preroll_frames: if worker.vad_mode == 0 {
                0
            } else {
                VAD_PREROLL_FRAMES
            },
            generation_id: session.generation_id,
            first_sample_index: first_sample,
            frame_count,
            carrier_active: u32::from(qualified.carrier_active),
            subaudible_active: u32::from(qualified.subaudible_active),
            receiver_keyed: u32::from(qualified.rx_keyed),
            ctcss_decoded_index: decoded,
            dcs_valid: u32::from(detected.dcs_valid),
            rssi_peak: detected.rssi_peak,
            rssi_updated: u32::from(detected.rssi_updated),
            ctcss_decoder_peak: detected.ctcss_decoder_peak,
            input_peak,
            input_rms,
            input_rail_samples: input_rails,
            output_peak,
            output_rms,
            output_rail_samples: output_rails,
            periodic_status_due: u32::from(due),
        })
    };
    OK
}

unsafe fn render_ring(
    port: ProgramRingPort,
    output: &mut [f32],
    result: &mut ProgramRingResult,
) -> Result<(), c_int> {
    output.fill(0.0);
    if let Some(render) = port.render_f32 {
        let status = unsafe {
            render(
                port.context,
                output.as_mut_ptr(),
                output.len() as u32,
                result,
            )
        };
        if status != 0
            || output.iter().any(|sample| !sample.is_finite())
            || !(0..=1).contains(&result.receiver_keyed)
            || !(0..=1).contains(&result.dcs_valid)
            || result.ctcss_decoded_index < -1
            || result.ctcss_decoded_index >= ctcss_client::TONE_COUNT as i32
        {
            output.fill(0.0);
            return Err(PROVIDER_FAILED);
        }
    }
    Ok(())
}

fn render_ctcss(worker: &mut TransmitWorker, output: &transmit_signaling::Output, count: usize) {
    worker.ctcss[..count].fill(0.0);
    for span in &output.render_spans[..output.render_span_count] {
        let start = span.frame_offset as usize;
        let frames = span.frame_count as usize;
        let destination = worker.ctcss[start..start + frames].as_mut_ptr();
        let tail_frequency = span.ctcss_render.tail_tone_hz;
        let frequency = if tail_frequency > 0.0 {
            tail_frequency
        } else {
            worker
                .ctcss_tx
                .legacy_frequency(f64::from(span.ctcss_frequency_tenths_hz) / 10.0)
        };
        unsafe {
            worker.ctcss_tx.generate(
                destination,
                span.frame_count,
                frequency,
                worker.ctcss_peak,
                u32::from(span.logical_ptt && span.ctcss_render.enabled != 0),
                span.ctcss_render.phase_shift_degrees,
            )
        };
    }
}

fn render_dcs(
    worker: &mut TransmitWorker,
    output: &transmit_signaling::Output,
    count: usize,
) -> Result<(), c_int> {
    worker.dcs_normal_raw[..count].fill(0.0);
    worker.dcs_turnoff_raw[..count].fill(0.0);
    for span in &output.render_spans[..output.render_span_count] {
        let start = span.frame_offset as usize;
        let destination = if span.dcs_turnoff_active {
            &mut worker.dcs_turnoff_raw
        } else {
            &mut worker.dcs_normal_raw
        };
        unsafe {
            worker.dcs.generate(
                destination[start..].as_mut_ptr(),
                span.frame_count,
                worker.dcs_peak,
                u32::from(span.logical_ptt && worker.dcs_enabled),
                u32::from(span.dcs_turnoff_active),
            )
        }?;
    }
    Ok(())
}

const TX_OVERLOAD_PEAK: f32 = 0.9;
const TX_GAIN_RELEASE_STEP: f32 = 1.0 / (NATIVE_SAMPLE_RATE_HZ as f32 / 10.0);

fn route_tone(route: OutputRoute, ctcss: f32, dcs: f32, gain: f32, bias: f32) -> f32 {
    if route.tone() {
        ctcss * gain + bias + dcs
    } else {
        0.0
    }
}

fn route_sample(
    route: OutputRoute,
    voice: f32,
    ctcss: f32,
    dcs: f32,
    tone_gain: f32,
    bias: f32,
) -> f32 {
    let mut value = 0.0_f32;
    if route.voice() {
        value += voice;
    }
    value += route_tone(route, ctcss, dcs, tone_gain, bias);
    value.clamp(-1.0, 1.0)
}

/// Produce exactly one variable-size native playback span.
pub(crate) unsafe extern "C" fn transmit(
    session: *mut Session,
    output: *mut f32,
    frame_count: u32,
    controls: *const TransmitInput,
    result: *mut TransmitResult,
) -> c_int {
    let Some(current) = (unsafe { session.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    if current.profile.is_some() {
        return UNSUPPORTED;
    }
    unsafe {
        transmit_inner(
            current,
            output,
            frame_count,
            controls,
            result,
            &mut PreparedOutputs::default(),
        )
    }
}

/// Return actions from the exact TX call that produced the PCM, never a later query.
pub(crate) unsafe extern "C" fn transmit_profiled(
    session: *mut Session,
    output: *mut f32,
    frame_count: u32,
    controls: *const TransmitInput,
    result: *mut ProfileTransmitResult,
) -> c_int {
    if !unsafe { record_fits(result) } {
        return INVALID_ARGUMENT;
    }
    let result = unsafe { &mut *result };
    *result = ProfileTransmitResult {
        struct_size: size_of::<ProfileTransmitResult>() as u32,
        ..Default::default()
    };
    let Some(current) = (unsafe { session.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    let Some(profile) = current.profile else {
        return UNSUPPORTED;
    };
    if frame_count > current.maximum_frames[1] {
        return FRAME_COUNT_EXCEEDED;
    }
    if output.is_null() {
        return INVALID_ARGUMENT;
    }
    unsafe { ptr::write_bytes(output, 0, frame_count as usize * 2) };
    let Some(controls) = (unsafe { controls.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    if profile.encode != crate::profile::DSP && controls.forced_ctcss_tenths_hz != 0 {
        return UNSUPPORTED;
    }
    unsafe {
        transmit_inner(
            current,
            output,
            frame_count,
            controls,
            &mut result.result,
            &mut result.outputs,
        )
    }
}

/// Shared sample-clocked implementation; only the owning callback sees mutable TX state.
unsafe fn transmit_inner(
    session: &Session,
    output: *mut f32,
    frame_count: u32,
    controls: *const TransmitInput,
    result: *mut TransmitResult,
    prepared: &mut PreparedOutputs,
) -> c_int {
    if output.is_null() || result.is_null() || controls.is_null() || frame_count == 0 {
        return INVALID_ARGUMENT;
    }
    unsafe { ptr::write_bytes(output, 0, frame_count as usize * 2) };
    if !session.warmed.load(Ordering::Acquire) {
        return NOT_READY;
    }
    let _busy = match enter(&session.transmit_busy) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let worker = unsafe { &mut *session.transmit.get() };
    let count = frame_count as usize;
    if count > worker.maximum_frames {
        return FRAME_COUNT_EXCEEDED;
    }
    let controls = unsafe { *controls };
    let mut ring = ProgramRingResult::default();
    if unsafe {
        render_ring(
            session.program_ring,
            &mut worker.program[..count],
            &mut ring,
        )
    }
    .is_err()
    {
        worker.programme_delay.clear();
        provider_failure(session, false, worker.sample_index);
        return PROVIDER_FAILED;
    }
    let playout = worker.programme_delay.render(
        &mut worker.program[..count],
        controls.external_ptt_request != 0,
        controls.physical_ptt_applied != 0,
        controls.render_admitted != 0,
        ring.preserve_timing == 1,
        crate::voice_catch_up::Subaudible {
            // The ring validator bounds this to -1 and the CTCSS table indexes.
            ctcss_decoded_index: ring.ctcss_decoded_index as i8,
            dcs_valid: ring.dcs_valid != 0,
        },
    );
    if unsafe {
        run_processor(
            worker.ports.transmit_program,
            &worker.program[..count],
            &mut worker.processed[..count],
        )
    }
    .is_err()
    {
        worker.programme_delay.clear();
        provider_failure(session, false, worker.sample_index);
        return PROVIDER_FAILED;
    }
    unsafe {
        worker.test_tone.render(
            worker.processed.as_mut_ptr(),
            frame_count,
            controls.calibrated_test_tone,
        )
    };
    let (program_peak, program_rms, program_rails) = measure(&worker.processed[..count]);
    let signaling = match worker.signaling.tick(transmit_signaling::Input {
        native_frame_count: frame_count,
        tx_render_admitted: controls.render_admitted != 0,
        external_ptt_request: controls.external_ptt_request != 0 || playout.hold,
        physical_ptt_applied: controls.physical_ptt_applied != 0,
        decoded_ctcss: i32::from(playout.subaudible.ctcss_decoded_index),
        dcs_valid: playout.subaudible.dcs_valid,
        ctcss_inhibit: controls.ctcss_inhibit != 0,
        forced_ctcss_tenths_hz: controls.forced_ctcss_tenths_hz,
    }) {
        Ok(value) => value,
        Err(_) => return INVALID_ARGUMENT,
    };
    if session
        .profile
        .is_some_and(|profile| profile.encode == crate::profile::EXTERNAL)
    {
        worker.ctcss[..count].fill(0.0);
    } else {
        render_ctcss(worker, &signaling, count);
    }
    if render_dcs(worker, &signaling, count).is_err() {
        provider_failure(session, false, worker.sample_index);
        return PROVIDER_FAILED;
    }
    if unsafe {
        run_processor(
            worker.ports.transmit_dcs_normal_filter,
            &worker.dcs_normal_raw[..count],
            &mut worker.dcs_normal_filtered[..count],
        )
    }
    .is_err()
    {
        provider_failure(session, false, worker.sample_index);
        return PROVIDER_FAILED;
    }
    if unsafe {
        run_processor(
            worker.ports.transmit_dcs_turnoff_filter,
            &worker.dcs_turnoff_raw[..count],
            &mut worker.dcs_turnoff_filtered[..count],
        )
    }
    .is_err()
    {
        provider_failure(session, false, worker.sample_index);
        return PROVIDER_FAILED;
    }
    worker.active[..count].fill(0);
    for span in &signaling.render_spans[..signaling.render_span_count] {
        if span.logical_ptt {
            let start = span.frame_offset as usize;
            worker.active[start..start + span.frame_count as usize].fill(1);
        }
    }
    let output_routes = [
        (
            worker.output_a_route,
            worker.output_a_tone_gain,
            worker.output_a_tone_bias,
        ),
        (
            worker.output_b_route,
            worker.output_b_tone_gain,
            worker.output_b_tone_bias,
        ),
    ];
    let render_admitted = controls.render_admitted != 0;
    let mut overload = [false; 2];
    let mut ceiling = [1.0_f32; 2];
    // All programme for this callback is already available. Apply one safe
    // voice gain cap per channel, with the generated signaling left at its
    // calibrated level. A normal callback needs no attenuation.
    for index in playout.mute_prefix..count {
        let voice = worker.processed[index];
        if voice == 0.0 {
            continue;
        }
        let ctcss = worker.ctcss[index];
        let dcs = worker.dcs_normal_filtered[index] + worker.dcs_turnoff_filtered[index];
        for (channel, (route, gain, bias)) in output_routes.into_iter().enumerate() {
            if !route.voice() || !route.admitted(worker.active[index] != 0, render_admitted) {
                continue;
            }
            let tone = route_tone(route, ctcss, dcs, gain, bias);
            let peak = (voice + tone).abs();
            overload[channel] |= peak > 1.0;
            if peak > TX_OVERLOAD_PEAK {
                let available = (TX_OVERLOAD_PEAK - tone * voice.signum()).max(0.0);
                ceiling[channel] = ceiling[channel].min(available / voice.abs());
            }
        }
    }
    for (ceiling, overload) in ceiling.iter_mut().zip(overload) {
        if !overload {
            *ceiling = 1.0;
        }
    }

    let output_slice = unsafe { slice::from_raw_parts_mut(output, count * 2) };
    for (index, stereo) in output_slice
        .chunks_exact_mut(2)
        .enumerate()
        .skip(playout.mute_prefix)
    {
        let ctcss = worker.ctcss[index];
        let dcs = worker.dcs_normal_filtered[index] + worker.dcs_turnoff_filtered[index];
        for (channel, (route, tone_gain, tone_bias)) in output_routes.into_iter().enumerate() {
            let gain = &mut worker.output_voice_gain[channel];
            if !route.admitted(worker.active[index] != 0, render_admitted) {
                *gain = 1.0;
                continue;
            }
            *gain = gain.min(ceiling[channel]);
            stereo[channel] = route_sample(
                route,
                worker.processed[index] * *gain,
                ctcss,
                dcs,
                tone_gain,
                tone_bias,
            );
            *gain = (*gain + TX_GAIN_RELEASE_STEP).min(ceiling[channel]);
        }
    }
    let first_sample = worker.sample_index;
    worker.sample_index = worker.sample_index.saturating_add(u64::from(frame_count));
    let due = publication_due(
        worker.sample_index,
        &mut worker.next_publication_frame,
        worker.publication_interval_frames,
    );
    let (output_peak, output_rms, output_rails) = measure(output_slice);
    *prepared = PreparedOutputs {
        logical_ptt: u32::from(signaling.logical_ptt),
        external_ctcss_enable: u32::from(
            session
                .profile
                .is_some_and(|profile| profile.encode == crate::profile::EXTERNAL)
                && signaling.logical_ptt
                && signaling.ctcss_render.enabled != 0
                && controls.ctcss_inhibit == 0,
        ),
    };
    if signaling.logical_ptt_raised || signaling.logical_ptt_released {
        push_edge(
            &session.transmit_events,
            session.generation_id,
            worker.sample_index,
            EventKind::Ptt,
            i32::from(signaling.logical_ptt),
        );
    }
    if signaling.ctcss_status_event {
        push_edge(
            &session.transmit_events,
            session.generation_id,
            worker.sample_index,
            EventKind::CtcssTransmit,
            signaling.signal_mode.tx_ctcss_frequency_tenths_hz,
        );
    }
    if let Some(blanking) = signaling.receiver_blanking_arm {
        session
            .shared
            .receiver_blanking_ms
            .store(blanking.duration_ms, Ordering::Release);
        push_edge(
            &session.transmit_events,
            session.generation_id,
            worker.sample_index,
            EventKind::ReceiverBlanking,
            blanking.duration_ms,
        );
    }
    session
        .shared
        .logical_ptt
        .store(signaling.logical_ptt, Ordering::Release);
    session
        .snapshot
        .transmit_frames
        .store(worker.sample_index, Ordering::Relaxed);
    session
        .snapshot
        .transmit_program_peak
        .store(program_peak.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .transmit_program_rms
        .store(program_rms.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .transmit_output_peak
        .store(output_peak.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .transmit_output_rms
        .store(output_rms.to_bits(), Ordering::Relaxed);
    session
        .snapshot
        .transmit_program_rails
        .fetch_add(program_rails, Ordering::Relaxed);
    session
        .snapshot
        .transmit_output_rails
        .fetch_add(output_rails, Ordering::Relaxed);
    session
        .snapshot
        .logical_ptt
        .store(signaling.logical_ptt, Ordering::Release);
    store_ring(&session.snapshot, ring.observation);
    unsafe {
        result.write(TransmitResult {
            generation_id: session.generation_id,
            first_sample_index: first_sample,
            frame_count,
            logical_ptt: u32::from(signaling.logical_ptt),
            transmitter_state: signaling.transmitter_state,
            selected_ctcss_tenths_hz: signaling.signal_mode.tx_ctcss_frequency_tenths_hz,
            program_peak,
            program_rms,
            program_rail_samples: program_rails,
            output_peak,
            output_rms,
            output_rail_samples: output_rails,
            periodic_status_due: u32::from(due),
            program_ring: ring.observation,
        })
    };
    OK
}

fn store_ring(snapshot: &AtomicSnapshot, ring: RingObservation) {
    snapshot
        .ring_occupancy
        .store(ring.occupancy_frames, Ordering::Relaxed);
    snapshot
        .ring_reserve
        .store(ring.reserve_frames, Ordering::Relaxed);
    snapshot
        .ring_target
        .store(ring.target_frames, Ordering::Relaxed);
    snapshot
        .ring_capacity
        .store(ring.capacity_frames, Ordering::Relaxed);
    snapshot
        .ring_ratio
        .store(ring.ratio.to_bits(), Ordering::Relaxed);
    snapshot
        .ring_underruns
        .store(ring.underrun_samples, Ordering::Relaxed);
    snapshot
        .ring_overruns
        .store(ring.overrun_samples, Ordering::Relaxed);
    snapshot
        .ring_concealment
        .store(ring.concealment_samples, Ordering::Release);
}

fn load_ring(snapshot: &AtomicSnapshot) -> RingObservation {
    RingObservation {
        occupancy_frames: snapshot.ring_occupancy.load(Ordering::Relaxed),
        reserve_frames: snapshot.ring_reserve.load(Ordering::Relaxed),
        target_frames: snapshot.ring_target.load(Ordering::Relaxed),
        capacity_frames: snapshot.ring_capacity.load(Ordering::Relaxed),
        ratio: f64::from_bits(snapshot.ring_ratio.load(Ordering::Relaxed)),
        underrun_samples: snapshot.ring_underruns.load(Ordering::Relaxed),
        overrun_samples: snapshot.ring_overruns.load(Ordering::Relaxed),
        concealment_samples: snapshot.ring_concealment.load(Ordering::Acquire),
    }
}

/// Read the latest independently published RX/TX observations without locking.
pub(crate) unsafe extern "C" fn snapshot(session: *const Session, output: *mut Snapshot) -> c_int {
    let Some(session) = (unsafe { session.as_ref() }) else {
        return INVALID_ARGUMENT;
    };
    if output.is_null() {
        return INVALID_ARGUMENT;
    }
    unsafe {
        output.write(Snapshot {
            raw_receiver_keyed: u32::from(
                session.snapshot.raw_receiver_keyed.load(Ordering::Relaxed),
            ),
            rf_burst_id: session.snapshot.rf_burst_id.load(Ordering::Relaxed),
            vad_mode: session.snapshot.vad_mode.load(Ordering::Relaxed),
            vad_voice_active: u32::from(session.snapshot.vad_voice_active.load(Ordering::Relaxed)),
            vad_score: f32::from_bits(session.snapshot.vad_score.load(Ordering::Relaxed)),
            vad_voice_sample_index: session
                .snapshot
                .vad_voice_sample_index
                .load(Ordering::Relaxed),
            vad_preroll_frames: session.snapshot.vad_preroll_frames.load(Ordering::Relaxed),
            generation_id: session.generation_id,
            receive_frames: session.snapshot.receive_frames.load(Ordering::Acquire),
            transmit_frames: session.snapshot.transmit_frames.load(Ordering::Acquire),
            receive_input_peak: f32::from_bits(
                session.snapshot.receive_input_peak.load(Ordering::Relaxed),
            ),
            receive_input_rms: f32::from_bits(
                session.snapshot.receive_input_rms.load(Ordering::Relaxed),
            ),
            receive_ctcss_decoder_peak: f32::from_bits(
                session
                    .snapshot
                    .receive_ctcss_decoder_peak
                    .load(Ordering::Relaxed),
            ),
            receive_output_peak: f32::from_bits(
                session.snapshot.receive_output_peak.load(Ordering::Relaxed),
            ),
            receive_output_rms: f32::from_bits(
                session.snapshot.receive_output_rms.load(Ordering::Relaxed),
            ),
            transmit_program_peak: f32::from_bits(
                session
                    .snapshot
                    .transmit_program_peak
                    .load(Ordering::Relaxed),
            ),
            transmit_program_rms: f32::from_bits(
                session
                    .snapshot
                    .transmit_program_rms
                    .load(Ordering::Relaxed),
            ),
            transmit_output_peak: f32::from_bits(
                session
                    .snapshot
                    .transmit_output_peak
                    .load(Ordering::Relaxed),
            ),
            transmit_output_rms: f32::from_bits(
                session.snapshot.transmit_output_rms.load(Ordering::Relaxed),
            ),
            receive_input_rail_samples: session
                .snapshot
                .receive_input_rails
                .load(Ordering::Relaxed),
            receive_output_rail_samples: session
                .snapshot
                .receive_output_rails
                .load(Ordering::Relaxed),
            transmit_program_rail_samples: session
                .snapshot
                .transmit_program_rails
                .load(Ordering::Relaxed),
            transmit_output_rail_samples: session
                .snapshot
                .transmit_output_rails
                .load(Ordering::Relaxed),
            provider_failures: session.snapshot.provider_failures.load(Ordering::Relaxed),
            receive_event_drops: session.receive_events.drops.load(Ordering::Relaxed),
            transmit_event_drops: session.transmit_events.drops.load(Ordering::Relaxed),
            carrier_active: u32::from(session.snapshot.carrier.load(Ordering::Relaxed)),
            subaudible_active: u32::from(session.snapshot.subaudible.load(Ordering::Relaxed)),
            receiver_keyed: u32::from(session.snapshot.receiver_keyed.load(Ordering::Relaxed)),
            logical_ptt: u32::from(session.snapshot.logical_ptt.load(Ordering::Relaxed)),
            ctcss_decoded_index: session.snapshot.decoded_ctcss.load(Ordering::Relaxed),
            dcs_valid: u32::from(session.snapshot.dcs_valid.load(Ordering::Acquire)),
            program_ring: load_ring(&session.snapshot),
        })
    };
    OK
}

/// Pop one receive-owner event; return zero when no event is available.
pub(crate) unsafe extern "C" fn pop_receive_event(
    session: *const Session,
    output: *mut Event,
) -> u32 {
    let Some(session) = (unsafe { session.as_ref() }) else {
        return 0;
    };
    let Some(output) = (unsafe { output.as_mut() }) else {
        return 0;
    };
    u32::from(session.receive_events.pop(output))
}

/// Pop one transmit-owner event; return zero when no event is available.
pub(crate) unsafe extern "C" fn pop_transmit_event(
    session: *const Session,
    output: *mut Event,
) -> u32 {
    let Some(session) = (unsafe { session.as_ref() }) else {
        return 0;
    };
    let Some(output) = (unsafe { output.as_mut() }) else {
        return 0;
    };
    u32::from(session.transmit_events.pop(output))
}

/// Destroy a stopped session; passing null is harmless.
pub(crate) unsafe extern "C" fn destroy(session: *mut Session) {
    if !session.is_null() {
        unsafe { drop(Box::from_raw(session)) };
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    mod update_rekey {
        include!("session_update_rekey_tests.rs");
    }

    mod receive_failure {
        include!("session_receive_failure_tests.rs");
    }

    struct TestProcessor {
        bias: f32,
        gain: f32,
        calls: u32,
        nonzero_samples: u32,
        fail: bool,
    }

    impl Default for TestProcessor {
        fn default() -> Self {
            Self {
                bias: 0.0,
                gain: 1.0,
                calls: 0,
                nonzero_samples: 0,
                fail: false,
            }
        }
    }

    unsafe extern "C" fn test_process(
        context: *mut c_void,
        input: *const f32,
        output: *mut f32,
        frame_count: u32,
    ) -> c_int {
        let context = unsafe { &mut *context.cast::<TestProcessor>() };
        context.calls += 1;
        if context.fail {
            return -1;
        }
        for index in 0..frame_count as usize {
            let sample = unsafe { *input.add(index) };
            context.nonzero_samples += u32::from(sample != 0.0);
            unsafe {
                output
                    .add(index)
                    .write(sample * context.gain + context.bias)
            };
        }
        0
    }

    fn test_port(context: &mut TestProcessor) -> ProcessorPort {
        ProcessorPort {
            context: ptr::from_mut(context).cast::<c_void>(),
            process_f32: Some(test_process),
            ..ProcessorPort::default()
        }
    }

    fn valid_config() -> SessionConfig {
        SessionConfig {
            struct_size: size_of::<SessionConfig>() as u32,
            abi_version: ABI_VERSION,
            generation_id: 42,
            native_sample_rate_hz: NATIVE_SAMPLE_RATE_HZ,
            interleaved_channels: CANONICAL_CHANNELS,
            maximum_receive_frame_count: 16,
            maximum_transmit_frame_count: 16,
            publication_interval_ms: 50,
            receive_input_gain: 1.0,
            receive: ReceiveConfig {
                ctcss_decoder_gain: 1.0,
                ..ReceiveConfig::default()
            },
            qualification: QualificationConfig {
                carrier_source: 3,
                radio_duplex: 1,
                ..QualificationConfig::default()
            },
            transmit: TransmitConfig {
                output_a_route: 1,
                output_b_route: 1,
                ..TransmitConfig::default()
            },
            ..SessionConfig::default()
        }
    }

    #[test]
    fn advanced_transport_respects_physical_duplex_while_keyed() {
        for full_duplex in [false, true] {
            let mut config = valid_config();
            config.qualification.advanced_transport = 1;
            config.qualification.radio_duplex = u32::from(full_duplex);
            config.qualification.tx_off_delay_blocks = 1;
            let session = TestSession::prepared(&config, &SessionPorts::default());
            for _ in 0..240 {
                session.receive(true);
            }
            assert_eq!(session.receive(true).2.receiver_keyed, 1);
            assert_eq!(session.transmit(true).2.logical_ptt, 1);

            let (status, pcm, result) = session.receive(true);
            assert_eq!(status, OK);
            assert_eq!(result.input_peak, 0.25);
            assert_eq!(result.carrier_active, u32::from(full_duplex));
            assert_eq!(result.raw_receiver_keyed, u32::from(full_duplex));
            assert_eq!(result.receiver_keyed, u32::from(full_duplex));
            assert_eq!(pcm, [if full_duplex { 0.25 } else { 0.0 }; 4]);

            if !full_duplex {
                assert!((0..3_000).any(|_| session.transmit(false).2.logical_ptt == 0));
                for _ in 0..239 {
                    assert_eq!(session.receive(true).2.receiver_keyed, 0);
                }
                assert_eq!(session.receive(true).2.receiver_keyed, 1);
            }
        }
    }

    #[test]
    fn vad_retains_rf_requirements_and_normalizes_only_disabled_carrier() {
        for (carrier, tone_source, tone, flags, gain, requested, effective, raw) in [
            (0, 0, 0, 0, 1.0, 1, 2, 1),
            (0, 1, 0, 1, 1.0, 1, 2, 1),
            (8, 0, 0, 0, 1.0, 2, 2, 1),
            (0, 1, 0, 0, 1.0, 1, 1, 0),
            (0, 1, 1, 0, 1.0, 1, 1, 1),
            (3, 0, 0, 0, 1.0, 1, 1, 1),
            (7, 0, 0, 0, 1.0, 2, 2, 0),
            (7, 0, 0, 6, 1.0, 2, 2, 1),
            (0, 0, 0, 0, 0.0, 2, 2, 0),
        ] {
            let mut config = valid_config();
            config.receive.vad_mode = requested;
            config.receive.vad_external_delay = 1;
            config.qualification.carrier_source = carrier;
            config.qualification.subaudible_source = tone_source;
            config.qualification.subaudible_override = u32::from(flags == 1);
            config.receive_input_gain = gain;
            let session = TestSession::prepared(&config, &SessionPorts::default());
            let input = [0.0; 8];
            let mut output = [9.0; 4];
            let controls = ReceiveInput {
                hardware_carrier: 1,
                hardware_subaudible: tone,
                subaudible_override: flags,
                ..ReceiveInput::default()
            };
            let mut result = ReceiveResult::default();
            assert_eq!(
                unsafe {
                    receive(
                        session.0,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        4,
                        &controls,
                        &mut result,
                    )
                },
                OK
            );
            assert_eq!(
                result.raw_receiver_keyed, raw,
                "carrier={carrier}, tone={tone}"
            );
            assert_eq!(result.receiver_keyed, 0);
            assert_eq!(result.vad_mode, effective);
            assert_eq!(result.vad_preroll_frames, VAD_PREROLL_FRAMES);
            assert_eq!(result.vad_voice_sample_index, u64::MAX);
            assert_eq!(session.snapshot().raw_receiver_keyed, raw);
            assert_eq!(session.snapshot().vad_mode, effective);
        }
    }

    #[test]
    fn vad_internal_delay_keeps_one_buffer_and_invalidates_old_bursts() {
        let mut config = valid_config();
        config.receive.vad_mode = 1;
        config.receive.native_squelch_delay_frames = 2;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        for _ in 0..1921 {
            assert_eq!(session.receive(true).0, OK);
        }
        let worker = unsafe { &*(*session.0).receive.get() };
        assert_eq!(worker.delay.len(), VAD_PREROLL_FRAMES as usize);
        assert_eq!(worker.delay_valid, VAD_PREROLL_FRAMES as usize);
        assert_eq!(worker.delay[0], 0.25);
        assert_eq!(session.receive(false).1, [0.0; 4]);
        let worker = unsafe { &*(*session.0).receive.get() };
        assert_eq!(worker.delay_valid, 0);
        assert_eq!(session.receive(true).1, [0.0; 4]);
        let worker = unsafe { &*(*session.0).receive.get() };
        assert_eq!(worker.delay_valid, 4);
        config.receive.native_squelch_delay_frames = VAD_PREROLL_FRAMES + 1;
        let larger = TestSession::new(&config, &SessionPorts::default());
        assert_eq!(
            unsafe { &*(*larger.0).receive.get() }.delay.len(),
            VAD_PREROLL_FRAMES as usize + 1
        );
    }

    #[test]
    fn vad_uses_deemphasis_once_and_mode_changes_discard_storage_interpretation() {
        let mut config = valid_config();
        config.receive.vad_mode = 1;
        config.receive.native_squelch_delay_frames = VAD_PREROLL_FRAMES;
        let mut deemp = TestProcessor {
            gain: 1.0,
            bias: 0.125,
            ..TestProcessor::default()
        };
        let ports = SessionPorts {
            receive_deemphasis: test_port(&mut deemp),
            ..SessionPorts::default()
        };
        let session = TestSession::prepared(&config, &ports);
        deemp.calls = 0;
        assert_eq!(session.receive(true).0, OK);
        assert_eq!(deemp.calls, 1);
        assert_eq!(unsafe { &*(*session.0).receive.get() }.delay[0], 0.375);
        config.receive.vad_mode = 0;
        let mut update = ptr::null_mut();
        assert_eq!(unsafe { prepare_update(&config, &ports, &mut update) }, OK);
        assert_eq!(unsafe { apply_receive_update(session.0, update) }, OK);
        assert!(
            unsafe { &*(*session.0).receive.get() }
                .delay
                .iter()
                .all(|sample| *sample == 0.0)
        );
        unsafe { destroy_update(update) };
    }

    #[test]
    fn vad_same_configuration_keeps_history_and_changed_settings_rearm() {
        let mut config = valid_config();
        config.receive.vad_mode = 1;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let before = session.receive(true).2.rf_burst_id;
        assert_ne!(before, 0);
        for changed in [false, true] {
            if changed {
                config.receive.vad_hang_ms += 1;
            }
            let mut update = ptr::null_mut();
            assert_eq!(
                unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
                OK
            );
            assert_eq!(unsafe { apply_receive_update(session.0, update) }, OK);
            unsafe { destroy_update(update) };
            let after = session.receive(true).2.rf_burst_id;
            assert_eq!(after, before + u64::from(changed));
            let worker = unsafe { &*(*session.0).receive.get() };
            assert_eq!(worker.delay_valid, if changed { 4 } else { 8 });
        }
    }

    #[test]
    fn vad_receive_updates_rearm_channel_disabled_gain_and_delay_owner() {
        for change in 0..3 {
            let mut config = valid_config();
            config.receive.vad_mode = 1;
            let session = TestSession::prepared(&config, &SessionPorts::default());
            let original = session.receive(true).2.rf_burst_id;
            match change {
                0 => config.receive_channel = 1,
                1 => config.receive_input_gain = 0.0,
                _ => config.receive.vad_external_delay = 1,
            }
            let mut update = ptr::null_mut();
            assert_eq!(
                unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
                OK
            );
            assert_eq!(unsafe { apply_receive_update(session.0, update) }, OK);
            unsafe { destroy_update(update) };
            let result = session.receive(true).2;
            assert_eq!(result.raw_receiver_keyed, u32::from(change != 1));
            assert_eq!(result.receiver_keyed, 0);
            assert_eq!(result.rf_burst_id, original + u64::from(change != 1));
            assert_eq!(result.vad_voice_sample_index, u64::MAX);
        }
    }

    #[test]
    fn vad_deemphasis_failure_and_real_noise_squelch_gates_are_preserved() {
        let mut config = valid_config();
        config.receive.vad_mode = 1;
        let mut deemp = TestProcessor::default();
        let ports = SessionPorts {
            receive_deemphasis: test_port(&mut deemp),
            ..SessionPorts::default()
        };
        let session = TestSession::prepared(&config, &ports);
        // SAFETY: The retained port points to the live test-owned processor.
        unsafe { (*ports.receive_deemphasis.context.cast::<TestProcessor>()).fail = true };
        assert_eq!(session.receive(true).0, PROVIDER_FAILED);
        assert_eq!(session.snapshot().provider_failures, 1);
        // SAFETY: The retained port points to the same live test-owned processor.
        unsafe { (*ports.receive_deemphasis.context.cast::<TestProcessor>()).fail = false };
        assert_eq!(session.receive(true).0, OK);
        config.qualification.carrier_source = 1;
        config.maximum_receive_frame_count = 960;
        config.receive.squelch_open_level = 1;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let mut input = [0.0; 1920];
        let mut output = [0.0; 960];
        let mut result = ReceiveResult::default();
        let mut opened = false;
        for _ in 0..100 {
            assert_eq!(
                unsafe {
                    receive(
                        session.0,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        960,
                        &ReceiveInput::default(),
                        &mut result,
                    )
                },
                OK
            );
            opened |= result.raw_receiver_keyed != 0;
        }
        assert!(opened);
        for (index, sample) in input.iter_mut().enumerate() {
            *sample = if index % 4 < 2 { 0.9 } else { -0.9 };
        }
        for _ in 0..100 {
            assert_eq!(
                unsafe {
                    receive(
                        session.0,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        960,
                        &ReceiveInput::default(),
                        &mut result,
                    )
                },
                OK
            );
        }
        assert_eq!(result.raw_receiver_keyed, 0);
    }

    #[test]
    fn vad_provider_failures_leave_setup_empty_and_receive_fail_closed() {
        use crate::samplerate_client::{TestFailure, with_test_failure};
        let mut config = valid_config();
        config.receive.vad_mode = 1;
        config.receive.vad_external_delay = 1;
        with_test_failure(TestFailure::Create, || {
            let mut output = ptr::null_mut();
            assert_eq!(
                unsafe { create(&config, &SessionPorts::default(), &mut output) },
                PROVIDER_FAILED
            );
            assert!(output.is_null());
        });
        let session = TestSession::prepared(&config, &SessionPorts::default());
        assert_eq!(session.receive(true).0, OK);
        for failure in [TestFailure::Reset, TestFailure::Process] {
            let keyed = failure == TestFailure::Process;
            with_test_failure(failure, || {
                assert_eq!(session.receive(keyed).0, PROVIDER_FAILED);
            });
            assert_eq!(session.receive(keyed).0, OK);
        }
        assert_eq!(session.snapshot().provider_failures, 2);
        config.qualification.carrier_source = 4;
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
            OK
        );
        assert_eq!(unsafe { apply_receive_update(session.0, update) }, OK);
        unsafe { destroy_update(update) };
        with_test_failure(TestFailure::Reset, || {
            assert_eq!(session.receive(false).0, PROVIDER_FAILED);
        });
        assert_eq!(session.receive(false).0, OK);
        assert_eq!(session.snapshot().provider_failures, 3);
    }

    #[test]
    fn vad_off_preserves_the_existing_positive_receive_setup_bound() {
        let mut config = valid_config();
        config.maximum_receive_frame_count = 4097;
        let session = TestSession::new(&config, &SessionPorts::default());
        assert_eq!(unsafe { &*(*session.0).receive.get() }.maximum_frames, 4097);
    }

    #[test]
    fn vad_pending_keeps_raw_external_pcm_but_does_not_admit_receive() {
        let mut config = valid_config();
        config.qualification.carrier_source = 3;
        config.receive.vad_mode = 1;
        config.receive.vad_hang_ms = 1000;
        config.receive.vad_external_delay = 1;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let (status, output, result) = session.receive(true);
        assert_eq!(status, OK);
        assert_eq!(result.raw_receiver_keyed, 1);
        assert_eq!(result.receiver_keyed, 0);
        assert_eq!(output, [0.25; 4]);
    }

    #[test]
    fn generic_external_cor_requires_a_valid_snapshot_and_independent_tone() {
        let mut config = valid_config();
        config.qualification.carrier_source = 7;
        config.qualification.subaudible_source = 1;
        let mut session = ptr::null_mut();
        assert_eq!(
            unsafe { create(&config, &SessionPorts::default(), &mut session) },
            OK
        );
        assert_eq!(unsafe { warm(session) }, OK);
        let input = [0.0; 8];
        let mut output = [0.0; 4];
        for (flags, tone, carrier, keyed) in [
            (0, 1, 0, 0),
            (1, 1, 0, 0),
            (4, 1, 0, 0),
            (2, 1, 0, 0),
            (6, 0, 1, 0),
            (7, 0, 1, 1),
            (6, 1, 1, 1),
        ] {
            let controls = ReceiveInput {
                hardware_carrier: 1,
                parallel_carrier: 1,
                hardware_subaudible: tone,
                subaudible_override: flags,
                ..ReceiveInput::default()
            };
            let mut result = ReceiveResult::default();
            assert_eq!(
                unsafe {
                    receive(
                        session,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        4,
                        &controls,
                        &mut result,
                    )
                },
                OK
            );
            assert_eq!(
                (result.carrier_active, result.receiver_keyed),
                (carrier, keyed),
                "flags={flags}, tone={tone}"
            );
        }
        let invalid = ReceiveInput {
            subaudible_override: 32,
            ..ReceiveInput::default()
        };
        assert_eq!(
            unsafe {
                receive(
                    session,
                    input.as_ptr(),
                    output.as_mut_ptr(),
                    4,
                    &invalid,
                    &mut ReceiveResult::default(),
                )
            },
            INVALID_ARGUMENT
        );
        unsafe { destroy(session) };
    }

    #[test]
    fn external_tone_requires_its_own_valid_snapshot_even_with_override() {
        let mut config = valid_config();
        config.qualification.carrier_source = 8;
        config.qualification.subaudible_source = 6;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        for (flags, expected) in [(24, 1), (0, 0), (16, 0), (1, 0), (8, 0), (9, 1)] {
            let controls = ReceiveInput {
                hardware_subaudible: 1,
                parallel_subaudible: 1,
                subaudible_override: flags,
                ..Default::default()
            };
            let mut result = ReceiveResult::default();
            // SAFETY: all spans belong to this test and the session is warmed.
            assert_eq!(
                unsafe {
                    receive(
                        session.0,
                        [0.0; 8].as_ptr(),
                        [0.0; 4].as_mut_ptr(),
                        4,
                        &controls,
                        &mut result,
                    )
                },
                OK
            );
            assert_eq!(result.receiver_keyed, expected, "flags {flags}");
        }
    }

    #[test]
    fn dormant_external_tone_levels_do_not_change_usb_or_dsp_qualification() {
        let mut config = valid_config();
        config.qualification.carrier_source = 8;
        config.qualification.subaudible_source = 1;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let controls = ReceiveInput {
            subaudible_override: 24,
            hardware_subaudible: 0,
            ..Default::default()
        };
        let mut result = ReceiveResult::default();
        // SAFETY: owned warmed session and disjoint complete buffers.
        assert_eq!(
            unsafe {
                receive(
                    session.0,
                    [0.0; 8].as_ptr(),
                    [0.0; 4].as_mut_ptr(),
                    4,
                    &controls,
                    &mut result,
                )
            },
            OK
        );
        assert_eq!(result.receiver_keyed, 0);
    }

    #[test]
    fn explicit_open_carrier_still_requires_the_selected_tone_qualifier() {
        for (source, tone, keyed) in [(0, 0, 1), (1, 0, 0), (1, 1, 1)] {
            let mut config = valid_config();
            config.qualification.carrier_source = 8;
            config.qualification.subaudible_source = source;
            let mut session = ptr::null_mut();
            let input = [0.0; 8];
            let mut output = [0.0; 4];
            let controls = ReceiveInput {
                hardware_subaudible: tone,
                ..ReceiveInput::default()
            };
            let mut result = ReceiveResult::default();
            // SAFETY: the test owns this session and all complete PCM/control buffers.
            unsafe {
                assert_eq!(create(&config, &SessionPorts::default(), &mut session), OK);
                assert_eq!(warm(session), OK);
                assert_eq!(
                    receive(
                        session,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        4,
                        &controls,
                        &mut result
                    ),
                    OK
                );
                assert_eq!(result.carrier_active, 1);
                assert_eq!(result.receiver_keyed, keyed);
                destroy(session);
            }
        }
    }

    fn create_result(config: &SessionConfig) -> c_int {
        let ports = SessionPorts::default();
        let mut session = ptr::null_mut();
        let result = unsafe { create(config, &ports, &mut session) };
        if result == OK {
            assert!(!session.is_null());
            unsafe { destroy(session) };
        } else {
            assert!(session.is_null());
        }
        result
    }

    #[test]
    fn released_provider_receive_setup_error_keeps_output_null() {
        let config = valid_config();
        assert_eq!(
            dcs_client::with_test_fault(dcs_client::TestFault::RxCreateFailed, || {
                create_result(&config)
            }),
            PROVIDER_FAILED
        );
    }

    #[test]
    fn released_provider_transmit_setup_errors_keep_output_null() {
        let config = valid_config();
        for fault in [
            dcs_client::TestFault::TxCreateFailed,
            dcs_client::TestFault::TxConfigureFailed,
        ] {
            assert_eq!(
                dcs_client::with_test_fault(fault, || create_result(&config)),
                PROVIDER_FAILED
            );
        }
    }

    #[test]
    fn ctcss_transmit_setup_error_keeps_output_null() {
        let config = valid_config();
        assert_eq!(
            ctcss_client::with_test_tx_create_failure(|| create_result(&config)),
            PROVIDER_FAILED
        );
    }

    #[test]
    fn incompatible_dcs_descriptor_fails_receive_and_transmit_validation() {
        let mut config = valid_config();
        config.receive.dcs_enabled = 1;
        config.receive.dcs_code = 23;
        assert_eq!(
            dcs_client::with_test_fault(dcs_client::TestFault::Unsupported, || {
                create_result(&config)
            }),
            UNSUPPORTED
        );
        config.receive.dcs_enabled = 0;
        config.transmit.dcs_transmit_enabled = 1;
        config.transmit.dcs_code = 23;
        assert!(matches!(
            dcs_client::with_test_fault(dcs_client::TestFault::Unsupported, || {
                transmit_config(config.transmit)
            }),
            Err(UNSUPPORTED)
        ));
    }

    #[test]
    fn rejected_dcs_prepared_update_preserves_live_transmit() {
        let mut config = valid_config();
        config.transmit.dcs_transmit_enabled = 1;
        config.transmit.dcs_code = 23;
        config.transmit.dcs_peak = 0.1;
        config.transmit.output_a_route = 3;
        config.transmit.output_a_tone_gain = 1.0;
        let baseline = TestSession::prepared(&config, &SessionPorts::default());
        let live = dcs_client::with_test_fault(dcs_client::TestFault::TxUpdateFailed, || {
            TestSession::prepared(&config, &SessionPorts::default())
        });
        for _ in 0..37 {
            assert_eq!(live.transmit(true), baseline.transmit(true));
        }
        config.transmit.dcs_code = 25;
        config.transmit.dcs_inverted = 1;
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
            OK
        );
        assert_eq!(
            unsafe { apply_transmit_update(live.0, update) },
            PROVIDER_FAILED
        );
        assert!(!unsafe { &*update }.transmit_applied.load(Ordering::Relaxed));
        unsafe { destroy_update(update) };
        assert_eq!(live.transmit(true), baseline.transmit(true));
    }

    #[test]
    fn dcs_generate_failure_reports_provider_failure_without_output() {
        let config = valid_config();
        let session = dcs_client::with_test_fault(dcs_client::TestFault::TxGenerateFailed, || {
            TestSession::prepared(&config, &SessionPorts::default())
        });
        let (status, output, _) = session.transmit(true);
        assert_eq!(status, PROVIDER_FAILED);
        assert_eq!(output, [0.0; 8]);
        assert_eq!(session.snapshot().provider_failures, 1);
    }

    #[test]
    fn event_queue_is_bounded_fifo() {
        let queue = EventQueue::new();
        for value in 0..EVENT_CAPACITY as i32 {
            queue.push(Event {
                value,
                ..Event::default()
            });
        }
        queue.push(Event {
            value: 99,
            ..Event::default()
        });
        assert_eq!(queue.drops.load(Ordering::Relaxed), 1);
        let mut event = Event::default();
        for value in 0..EVENT_CAPACITY as i32 {
            assert!(queue.pop(&mut event));
            assert_eq!(event.value, value);
        }
        assert!(!queue.pop(&mut event));
    }

    #[test]
    fn publication_deadline_has_no_partition_drift() {
        let mut next = 2_400;
        assert!(!publication_due(2_399, &mut next, 2_400));
        assert!(publication_due(2_401, &mut next, 2_400));
        assert_eq!(next, 4_800);
        assert!(publication_due(9_601, &mut next, 2_400));
        assert_eq!(next, 12_000);
    }

    #[test]
    fn transmit_reserves_composite_headroom_without_shaving_voice_peaks() {
        unsafe extern "C" fn voice_block(
            context: *mut c_void,
            _: *const f32,
            output: *mut f32,
            frame_count: u32,
        ) -> c_int {
            // The test retains this four-sample pattern for the entire prepared session.
            let voice = unsafe { &*context.cast::<[f32; 4]>() };
            let output = unsafe { slice::from_raw_parts_mut(output, frame_count as usize) };
            for (sample, source) in output.iter_mut().zip(voice.iter().cycle()) {
                *sample = *source;
            }
            OK
        }

        for dcs in [false, true] {
            for sign in [-1.0, 1.0] {
                for amplitude in [0.5, 1.0] {
                    let mut config = valid_config();
                    config.transmit.ctcss_transmit_enabled = u32::from(!dcs);
                    config.transmit.default_ctcss_frequency_tenths_hz = 1_000;
                    config.transmit.ctcss_peak = 0.0625;
                    config.transmit.dcs_transmit_enabled = u32::from(dcs);
                    config.transmit.dcs_code = 23;
                    config.transmit.dcs_peak = 0.0625;
                    config.transmit.output_a_route = 3;
                    config.transmit.output_b_route = 2;
                    config.transmit.output_a_tone_gain = 1.0;
                    config.transmit.output_b_tone_gain = 1.0;
                    config.transmit.output_a_tone_bias = 0.25 * sign;
                    config.transmit.output_b_tone_bias = 0.25 * sign;
                    let mut voice =
                        [0.875, 0.4375, 0.625, 0.25].map(|sample| sample * amplitude * sign);
                    let session = TestSession::prepared(
                        &config,
                        &SessionPorts {
                            transmit_program: ProcessorPort {
                                context: ptr::from_mut(&mut voice).cast(),
                                process_f32: Some(voice_block),
                                ..ProcessorPort::default()
                            },
                            ..SessionPorts::default()
                        },
                    );
                    config.transmit.output_a_route = 2;
                    let signaling_only = TestSession::prepared(&config, &SessionPorts::default());

                    let (status, composite, result) = session.transmit(true);
                    let (reference_status, tone, _) = signaling_only.transmit(true);
                    assert_eq!((status, reference_status, result.logical_ptt), (OK, OK, 1));
                    assert_eq!(result.program_peak, voice[0].abs());
                    let first_gain = (composite[0] - tone[0]) / voice[0];
                    if amplitude < 1.0 {
                        assert!((first_gain - 1.0).abs() < 1.0e-6);
                    } else {
                        assert!((voice[0] + tone[0]).abs() > 1.0);
                        assert!((0.0..1.0).contains(&first_gain));
                    }
                    for (index, input) in voice.into_iter().enumerate() {
                        assert_eq!(composite[index * 2 + 1], tone[index * 2 + 1]);
                        let actual = composite[index * 2];
                        assert!(actual.abs() <= 1.0);
                        assert!(
                            (actual - (input * first_gain + tone[index * 2])).abs() < 1.0e-6,
                            "a composite route must preserve voice shape below its actual tone reserve"
                        );
                    }
                    assert_eq!(result.output_rail_samples, 0);
                }
            }
        }
    }

    #[test]
    fn output_routes_and_meter_are_normalized() {
        assert!(OutputRoute::parse(5).is_err());
        assert_eq!(
            route_sample(OutputRoute::Voice, 2.0, 0.0, 0.0, 1.0, 0.0),
            1.0
        );
        assert_eq!(
            route_sample(OutputRoute::Tone, 0.0, -2.0, 0.0, 1.0, 0.0),
            -1.0
        );
        assert_eq!(
            route_sample(OutputRoute::Tone, 0.0, 0.1, 0.2, 2.0, 0.3),
            0.7
        );
        assert_eq!(
            route_sample(OutputRoute::Disabled, 1.0, 1.0, 1.0, 1.0, 1.0),
            0.0
        );
        let (peak, rms, rails) = measure(&[1.0, -1.0]);
        assert_eq!((peak, rms, rails), (1.0, 1.0, 2));
    }

    #[test]
    fn speaker_programme_has_independent_admission_without_rf_ptt() {
        let mut config = valid_config();
        config.transmit.output_a_route = 6;
        config.transmit.output_a_tone_bias = 0.75;
        assert_eq!(create_result(&config), OK, "speaker programme must prepare");
        let mut ring = TestRing::default();
        let mut processor = TestProcessor {
            gain: 2.0,
            ..TestProcessor::default()
        };
        let ports = SessionPorts {
            program_ring: ring_port(&mut ring),
            transmit_program: test_port(&mut processor),
            ..SessionPorts::default()
        };
        let session = TestSession::prepared(&config, &ports);
        for (admitted, sample, expected) in [
            (1, 0.125, 0.25),
            (1, 0.5, 1.0),
            (1, 1.0, TX_OVERLOAD_PEAK),
            (0, 1.0, 0.0),
            (1, -1.0, -TX_OVERLOAD_PEAK),
            (1, 0.0, 0.0),
        ] {
            ring.sample = sample;
            let controls = TransmitInput {
                render_admitted: admitted,
                ..TransmitInput::default()
            };
            let mut output = [9.0; 8];
            let mut result = TransmitResult::default();
            // SAFETY: the prepared session borrows live ports and complete disjoint spans.
            assert_eq!(
                unsafe { transmit(session.0, output.as_mut_ptr(), 4, &controls, &mut result) },
                OK
            );
            assert!(output.chunks_exact(2).all(|frame| frame == [expected, 0.0]));
            assert_eq!(result.logical_ptt, 0);
        }
    }

    #[test]
    fn callback_subaudible_override_admits_an_active_hardware_carrier() {
        let mut config = valid_config();
        config.qualification.carrier_source = 3;
        config.qualification.subaudible_source = 1;
        let ports = SessionPorts::default();
        let mut session = ptr::null_mut();
        assert_eq!(unsafe { create(&config, &ports, &mut session) }, OK);
        assert_eq!(unsafe { warm(session) }, OK);

        let input = [0.0; 8];
        let mut output = [0.0; 4];
        let mut result = ReceiveResult::default();
        let mut controls = ReceiveInput {
            hardware_carrier: 1,
            ..ReceiveInput::default()
        };
        assert_eq!(
            unsafe {
                receive(
                    session,
                    input.as_ptr(),
                    output.as_mut_ptr(),
                    4,
                    &controls,
                    &mut result,
                )
            },
            OK
        );
        assert_eq!(result.receiver_keyed, 0);

        controls.subaudible_override = 1;
        assert_eq!(
            unsafe {
                receive(
                    session,
                    input.as_ptr(),
                    output.as_mut_ptr(),
                    4,
                    &controls,
                    &mut result,
                )
            },
            OK
        );
        assert_eq!(result.receiver_keyed, 1);
        unsafe { destroy(session) };
    }

    #[test]
    fn receive_filter_selects_decoded_or_tail_prepared_notch() {
        let mut fixed = TestProcessor {
            bias: 1.0,
            ..TestProcessor::default()
        };
        let mut selected = TestProcessor {
            bias: 2.0,
            ..TestProcessor::default()
        };
        let mut other = TestProcessor {
            bias: 4.0,
            ..TestProcessor::default()
        };
        let mut tail = TestProcessor {
            bias: 8.0,
            ..TestProcessor::default()
        };
        let mut ports = Ports {
            receive_deemphasis: ProcessorPort::default(),
            receive_filter: test_port(&mut fixed),
            receive_ctcss_notch: [ProcessorPort::default(); ctcss_client::TONE_COUNT],
            receive_noise_reduction: ProcessorPort::default(),
            receive_dynamics: ProcessorPort::default(),
            transmit_program: ProcessorPort::default(),
            transmit_dcs_normal_filter: ProcessorPort::default(),
            transmit_dcs_turnoff_filter: ProcessorPort::default(),
            receive_ctcss_tail_notch: test_port(&mut tail),
        };
        ports.receive_ctcss_notch[5] = test_port(&mut selected);
        ports.receive_ctcss_notch[6] = test_port(&mut other);
        let input = [0.25, -0.25];
        let mut filtered = [0.0; 2];
        let mut notched = [0.0; 2];

        assert!(!unsafe {
            run_receive_filters(&ports, -1, false, &input, &mut filtered, &mut notched).unwrap()
        });
        assert_eq!(filtered, [1.25, 0.75]);
        assert_eq!(selected.calls, 0);
        assert!(unsafe {
            run_receive_filters(&ports, 5, false, &input, &mut filtered, &mut notched).unwrap()
        });
        assert_eq!(notched, [3.25, 2.75]);
        assert_eq!(selected.calls, 1);
        assert_eq!(other.calls, 0);

        assert!(unsafe {
            run_receive_filters(&ports, -1, true, &input, &mut filtered, &mut notched).unwrap()
        });
        assert_eq!(notched, [9.25, 8.75]);
        assert_eq!(tail.calls, 1);
        assert_eq!(selected.calls, 1);

        // SAFETY: Notch port five retains the live selected test processor.
        unsafe { (*ports.receive_ctcss_notch[5].context.cast::<TestProcessor>()).fail = true };
        assert_eq!(
            unsafe { run_receive_filters(&ports, 5, false, &input, &mut filtered, &mut notched) },
            Err(PROVIDER_FAILED)
        );
        assert_eq!(notched, [0.0; 2]);
    }

    #[test]
    fn dcs_normal_and_turnoff_sources_use_distinct_prepared_shapers() {
        let mut config = valid_config();
        config.transmit.dcs_transmit_enabled = 1;
        config.transmit.dcs_turnoff_enabled = 1;
        config.transmit.dcs_turnoff_duration_ms = 20;
        config.transmit.dcs_code = 0o023;
        config.transmit.dcs_peak = 0.1;
        config.transmit.output_a_route = 2;
        config.transmit.output_b_route = 2;

        let mut normal = TestProcessor {
            gain: 2.0,
            ..TestProcessor::default()
        };
        let mut turnoff = TestProcessor {
            gain: 3.0,
            ..TestProcessor::default()
        };
        let ports = SessionPorts {
            transmit_dcs_normal_filter: test_port(&mut normal),
            transmit_dcs_turnoff_filter: test_port(&mut turnoff),
            ..SessionPorts::default()
        };
        let mut session = ptr::null_mut();
        assert_eq!(unsafe { create(&config, &ports, &mut session) }, OK);
        assert_eq!(unsafe { warm(session) }, OK);

        let mut pcm = [0.0; 8];
        let mut result = TransmitResult::default();
        let keyed = TransmitInput {
            external_ptt_request: 1,
            physical_ptt_applied: 1,
            render_admitted: 1,
            ..TransmitInput::default()
        };
        assert_eq!(
            unsafe { transmit(session, pcm.as_mut_ptr(), 4, &keyed, &mut result) },
            OK
        );
        assert_eq!(normal.nonzero_samples, 4);
        assert_eq!(turnoff.nonzero_samples, 0);
        assert!(pcm.iter().all(|sample| sample.abs() == 0.2));

        let released = TransmitInput {
            physical_ptt_applied: 1,
            render_admitted: 1,
            ..TransmitInput::default()
        };
        assert_eq!(
            unsafe { transmit(session, pcm.as_mut_ptr(), 4, &released, &mut result) },
            OK
        );
        assert_eq!(normal.nonzero_samples, 4);
        assert!(turnoff.nonzero_samples > 0);
        assert!(pcm.iter().any(|sample| *sample != 0.0));
        unsafe { destroy(session) };
    }

    #[test]
    fn session_creation_rejects_nonsemantic_configuration_values() {
        assert_eq!(create_result(&valid_config()), OK);

        let mut invalid = Vec::new();
        let mut candidate = valid_config();
        candidate.receive.noise_filter_profile = 2;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.receive.squelch_open_level = MAX_SIGNED_PCM_LEVEL + 1;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.receive.squelch_hysteresis = MAX_SIGNED_PCM_LEVEL + 1;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.receive.vox_threshold = -1;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.receive.vox_hang_ms = i32::from(i16::MAX) + 1;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.receive.ctcss_tone_mask = 1_u64 << ctcss_client::TONE_COUNT;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.receive.ctcss_enabled = 1;
        candidate.receive.dcs_enabled = 1;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.receive.dcs_enabled = 1;
        candidate.receive.dcs_code = 0o1000;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.receive_input_gain = -1.0;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.qualification.rx_on_delay_blocks = 3_001;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.qualification.tx_off_delay_blocks = 3_001;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.transmit.ctcss_transmit_enabled = 1;
        candidate.transmit.dcs_transmit_enabled = 1;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.transmit.dcs_transmit_enabled = 1;
        candidate.transmit.dcs_code = 0o1000;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.transmit.dcs_inverted = 2;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.transmit.ctcss_peak = 1.01;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.transmit.dcs_peak = f32::NAN;
        invalid.push(candidate);
        candidate = valid_config();
        candidate.transmit.output_a_route = 5;
        invalid.push(candidate);

        for config in invalid {
            assert_eq!(create_result(&config), INVALID_ARGUMENT);
        }
    }

    #[test]
    fn prepared_update_preserves_running_audio_ptt_and_sample_clock() {
        let mut ring = TestRing {
            sample: 0.25,
            ..TestRing::default()
        };
        let mut config = valid_config();
        config.receive.native_squelch_delay_frames = 2;
        let session = TestSession::prepared(
            &config,
            &SessionPorts {
                program_ring: ring_port(&mut ring),
                ..SessionPorts::default()
            },
        );
        assert_eq!(session.receive(true).1, [0.0, 0.0, 0.25, 0.25]);
        assert_eq!(session.transmit(true).2.logical_ptt, 1);
        let mut update_config = config;
        update_config.generation_id += 1;
        update_config.receive_input_gain = 2.0;
        update_config.publication_interval_ms = 25;
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe { prepare_update(&update_config, &SessionPorts::default(), &mut update) },
            OK
        );
        assert_eq!(unsafe { apply_receive_update(session.0, update) }, OK);
        assert_eq!(unsafe { apply_transmit_update(session.0, update) }, OK);
        unsafe { destroy_update(update) };
        let (status, output, receive) = session.receive(true);
        assert_eq!((status, output), (OK, [0.5; 4]));
        assert_eq!(receive.first_sample_index, 4);
        assert_eq!(receive.generation_id, config.generation_id);
        let (status, output, transmit) = session.transmit(true);
        assert_eq!((status, output), (OK, [0.25; 8]));
        assert_eq!(transmit.first_sample_index, 4);
        assert_eq!(transmit.logical_ptt, 1);
    }

    #[test]
    fn prepared_update_retains_ctcss_and_dcs_transmit_phase() {
        for dcs in [false, true] {
            let mut config = valid_config();
            config.transmit.ctcss_transmit_enabled = u32::from(!dcs);
            config.transmit.default_ctcss_frequency_tenths_hz = 1_000;
            config.transmit.ctcss_peak = 0.1;
            config.transmit.dcs_transmit_enabled = u32::from(dcs);
            config.transmit.dcs_code = 23;
            config.transmit.dcs_peak = 0.1;
            config.transmit.output_a_route = 3;
            config.transmit.output_a_tone_gain = 1.0;
            let baseline = TestSession::prepared(&config, &SessionPorts::default());
            let updated = TestSession::prepared(&config, &SessionPorts::default());
            for _ in 0..37 {
                assert_eq!(baseline.transmit(true).1, updated.transmit(true).1);
            }
            config.receive_input_gain = 1.25;
            let mut update = ptr::null_mut();
            assert_eq!(
                unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
                OK
            );
            assert_eq!(unsafe { apply_transmit_update(updated.0, update) }, OK);
            unsafe { destroy_update(update) };
            for _ in 0..200 {
                let expected = baseline.transmit(true);
                let actual = updated.transmit(true);
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn prepared_update_changes_dcs_code_without_resetting_phase() {
        let mut config = valid_config();
        config.transmit.dcs_transmit_enabled = 1;
        config.transmit.dcs_code = 23;
        config.transmit.dcs_peak = 0.1;
        config.transmit.output_a_route = 3;
        config.transmit.output_a_tone_gain = 1.0;
        let old_code = TestSession::prepared(&config, &SessionPorts::default());
        let updated = TestSession::prepared(&config, &SessionPorts::default());
        config.transmit.dcs_code = 25;
        config.transmit.dcs_inverted = 1;
        let new_code = TestSession::prepared(&config, &SessionPorts::default());
        for _ in 0..37 {
            assert_eq!(old_code.transmit(true), updated.transmit(true));
            new_code.transmit(true);
        }
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
            OK
        );
        assert_eq!(unsafe { apply_transmit_update(updated.0, update) }, OK);
        unsafe { destroy_update(update) };
        let mut differs_from_old = false;
        for _ in 0..200 {
            let old = old_code.transmit(true);
            let expected = new_code.transmit(true);
            let actual = updated.transmit(true);
            differs_from_old |= actual.1 != old.1;
            assert_eq!(actual, expected);
        }
        assert!(differs_from_old);
    }

    #[test]
    fn singleton_dsp_ctcss_keeps_qualified_voice_and_keypad_and_releases_cleanly() {
        const FRAMES: usize = 960;
        use std::f64::consts::TAU;

        let mut config = valid_config();
        config.maximum_receive_frame_count = FRAMES as u32;
        config.receive.ctcss_enabled = 1;
        config.receive.ctcss_tone_mask = 1 << 11;
        config.receive.ctcss_decoder_gain = 10.0_f32.powf(36.0 / 20.0);
        config.receive.ctcss_relax = 1;
        config.qualification.carrier_source = 3;
        config.qualification.subaudible_source = 3;
        config.qualification.radio_duplex = 0;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let mut sample_index = 0;
        let mut process = |carrier: bool, tone_hz: f64, phase: f64, add: [f64; 2], ramp: bool| {
            let capture: [f32; FRAMES * 2] = std::array::from_fn(|channel| {
                let frame = channel / 2;
                let time = (sample_index + frame) as f64 / 48_000.0;
                let phase = if ramp && frame < FRAMES / 2 {
                    0.0
                } else {
                    phase
                };
                let tone = 0.0034 * (TAU * tone_hz * time + phase).sin();
                let interference = 0.21 * add.map(|hz| (TAU * hz * time).sin()).iter().sum::<f64>();
                let envelope = if ramp {
                    0.5 - 0.5 * (0.5 * TAU * frame as f64 / FRAMES as f64).cos()
                } else {
                    1.0
                };
                (tone + interference * envelope) as f32
            });
            sample_index += FRAMES;
            let mut output = [0.0; FRAMES];
            let mut result = ReceiveResult::default();
            let controls = ReceiveInput {
                hardware_carrier: u32::from(carrier),
                ..Default::default()
            };
            assert_eq!(
                unsafe {
                    receive(
                        session.0,
                        capture.as_ptr(),
                        output.as_mut_ptr(),
                        FRAMES as u32,
                        &controls,
                        &mut result,
                    )
                },
                OK
            );
            result
        };
        let mut quiet = ReceiveResult::default();
        for _ in 0..40 {
            quiet = process(true, 100.0, 0.0, [0.0; 2], false);
        }
        assert_eq!(quiet.ctcss_decoded_index, 11);
        assert!((2300.0..=2500.0).contains(&(quiet.ctcss_decoder_peak * 32_768.0)));
        for pair in [[153.7, 269.1], [150.0, 150.0], [941.0, 1209.0]] {
            for tick in 0..25 {
                let result = process(true, 100.0, 0.0, pair, tick == 0);
                assert_eq!((result.carrier_active, result.receiver_keyed), (1, 1));
            }
            for _ in 0..25 {
                let result = process(true, 100.0, 0.0, [0.0; 2], false);
                assert_eq!(result.receiver_keyed, 1);
            }
        }
        process(true, 100.0, TAU / 3.0, [0.0; 2], true);
        let reversed = process(true, 100.0, TAU / 3.0, [0.0; 2], false);
        assert_eq!((reversed.carrier_active, reversed.receiver_keyed), (1, 0));
        let released = process(false, 100.0, TAU / 3.0, [0.0; 2], false);
        assert_eq!((released.carrier_active, released.receiver_keyed), (0, 0));
        for _ in 0..40 {
            let wrong = process(true, 97.4, 0.0, [0.0; 2], false);
            assert_eq!(wrong.ctcss_decoded_index, -1);
        }
        process(false, 0.0, 0.0, [0.0; 2], false);
        for _ in 0..40 {
            quiet = process(true, 100.0, 0.0, [0.0; 2], false);
        }
        assert_eq!(quiet.ctcss_decoded_index, 11);
        for _ in 0..3 {
            quiet = process(true, 55.0, 0.0, [0.0; 2], false);
        }
        assert_eq!((quiet.carrier_active, quiet.receiver_keyed), (1, 0));
        for _ in 0..25 {
            let suppressed = process(true, 100.0, 0.0, [0.0; 2], false);
            assert_eq!(suppressed.ctcss_decoded_index, -1);
        }
        process(false, 0.0, 0.0, [0.0; 2], false);
        session.transmit(true);
        for _ in 0..40 {
            let own_transmit = process(true, 100.0, 0.0, [0.0; 2], false);
            assert_eq!(own_transmit.ctcss_decoded_index, -1);
        }
        session.transmit(false);
        let post_transmit = process(true, 100.0, 0.0, [0.0; 2], false);
        assert_eq!(
            (
                post_transmit.ctcss_decoded_index,
                post_transmit.receiver_keyed
            ),
            (-1, 0)
        );
    }

    #[test]
    fn single_tone_evidence_requires_fresh_carrier_and_the_same_receive_source() {
        let mut config = valid_config();
        config.maximum_receive_frame_count = 960;
        config.receive.ctcss_enabled = 1;
        config.receive.ctcss_tone_mask = 1 << 11;
        config.qualification.carrier_source = 7;
        config.qualification.subaudible_source = 3;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let input: Vec<f32> = (0..960)
            .flat_map(|index| {
                let sample = (std::f32::consts::TAU * 100.0 * index as f32 / 48_000.0).sin() * 0.2;
                [sample, sample]
            })
            .collect();
        let receive_tone = |carrier_valid| {
            let mut output = [0.0; 960];
            let mut result = ReceiveResult::default();
            let controls = ReceiveInput {
                hardware_subaudible: 1,
                subaudible_override: RECEIVE_EXTERNAL_COR_PRESENT
                    | if carrier_valid {
                        RECEIVE_EXTERNAL_COR_VALID
                    } else {
                        0
                    },
                ..ReceiveInput::default()
            };
            assert_eq!(
                unsafe {
                    receive(
                        session.0,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        960,
                        &controls,
                        &mut result,
                    )
                },
                OK
            );
            (result.ctcss_decoded_index, result.receiver_keyed)
        };
        let acquire = || {
            for _ in 0..40 {
                receive_tone(true);
            }
            assert_eq!(receive_tone(true), (11, 1));
        };
        let apply = |config: &SessionConfig| {
            let mut update = ptr::null_mut();
            assert_eq!(
                unsafe { prepare_update(config, &SessionPorts::default(), &mut update) },
                OK
            );
            assert_eq!(unsafe { apply_receive_update(session.0, update) }, OK);
            unsafe { destroy_update(update) };
        };

        acquire();
        config.receive_input_gain = 1.1;
        config.receive.ctcss_decoder_gain = 1.1;
        apply(&config);
        assert_eq!(receive_tone(true), (11, 1));

        assert_eq!(receive_tone(false), (-1, 0));
        assert_eq!(receive_tone(true), (-1, 0));
        acquire();

        config.receive_channel = 1;
        apply(&config);
        assert_eq!(receive_tone(true), (-1, 0));
        acquire();

        config.qualification.subaudible_source = 1;
        apply(&config);
        assert_eq!(receive_tone(true), (-1, 1));
    }

    #[test]
    fn prepared_update_never_calls_borrowed_ports_and_rejects_limits_before_mutation() {
        let config = valid_config();
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let mut processor = TestProcessor {
            fail: true,
            ..TestProcessor::default()
        };
        let ports = SessionPorts {
            receive_filter: test_port(&mut processor),
            ..SessionPorts::default()
        };
        let mut update = ptr::null_mut();
        assert_eq!(unsafe { prepare_update(&config, &ports, &mut update) }, OK);
        assert_eq!(processor.calls, 0);
        unsafe { destroy_update(update) };
        let mut changed = config;
        changed.maximum_receive_frame_count += 1;
        assert_eq!(
            unsafe { prepare_update(&changed, &SessionPorts::default(), &mut update) },
            OK
        );
        assert_eq!(
            unsafe { apply_receive_update(session.0, update) },
            UNSUPPORTED
        );
        assert_eq!(
            unsafe { apply_transmit_update(session.0, update) },
            UNSUPPORTED
        );
        unsafe { destroy_update(update) };
        assert_eq!(session.receive(true).2.first_sample_index, 0);
    }

    #[test]
    fn prepare_update_rejects_invalid_outputs_ports_and_runtime_configuration() {
        let config = valid_config();
        let mut ports = SessionPorts::default();
        let mut update = ptr::null_mut();

        assert_eq!(
            unsafe { prepare_update(&config, &ports, ptr::null_mut()) },
            INVALID_ARGUMENT
        );
        assert_eq!(
            unsafe { prepare_update(&config, ptr::null(), &mut update) },
            INVALID_ARGUMENT
        );
        assert!(update.is_null());

        ports.struct_size -= 1;
        assert_eq!(
            unsafe { prepare_update(&config, &ports, &mut update) },
            INVALID_ARGUMENT
        );
        assert!(update.is_null());

        let mut ring = TestRing::default();
        ports = SessionPorts::default();
        ports.program_ring.context = ptr::from_mut(&mut ring).cast();
        assert_eq!(
            unsafe { prepare_update(&config, &ports, &mut update) },
            INVALID_ARGUMENT
        );
        ports.program_ring.context = ptr::null_mut();
        ports.program_ring.render_f32 = Some(test_ring);
        assert_eq!(
            unsafe { prepare_update(&config, &ports, &mut update) },
            INVALID_ARGUMENT
        );
        ports.program_ring.render_f32 = None;
        ports.program_ring.warm = Some(test_warm);
        assert_eq!(
            unsafe { prepare_update(&config, &ports, &mut update) },
            INVALID_ARGUMENT
        );
        assert!(update.is_null());

        ports = SessionPorts::default();
        let mut invalid = config;
        invalid.maximum_receive_frame_count = 0;
        assert_eq!(
            unsafe { prepare_update(&invalid, &ports, &mut update) },
            INVALID_ARGUMENT
        );
        assert!(update.is_null());
        unsafe { destroy_update(ptr::null_mut()) };
    }

    #[test]
    fn prepared_receive_update_rebuilds_for_each_detector_control_change() {
        let edits: &[fn(&mut SessionConfig)] = &[
            |config| config.receive.noise_filter_profile = 1,
            |config| config.receive.ctcss_enabled = 1,
            |config| config.receive.ctcss_tone_mask = 1 << 11,
            |config| config.receive.ctcss_relax = 1,
            |config| {
                config.receive.dcs_enabled = 1;
                config.receive.dcs_code = 23;
            },
            |config| config.receive.dcs_code = 23,
            |config| config.receive.dcs_inverted = 1,
            |config| config.qualification.carrier_source = 1,
        ];

        for edit in edits {
            let config = valid_config();
            let session = TestSession::prepared(&config, &SessionPorts::default());
            let mut changed = config;
            edit(&mut changed);
            let mut update = ptr::null_mut();
            assert_eq!(
                unsafe { prepare_update(&changed, &SessionPorts::default(), &mut update) },
                OK
            );
            assert_eq!(unsafe { apply_receive_update(session.0, update) }, OK);
            unsafe { destroy_update(update) };
        }
    }

    #[test]
    fn prepared_update_guards_are_bounded_and_changed_storage_is_installed_once() {
        let config = valid_config();
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let mut processor = TestProcessor::default();
        let ports = SessionPorts {
            receive_filter: test_port(&mut processor),
            ..SessionPorts::default()
        };
        let mut changed = config;
        changed.receive.native_squelch_delay_frames = 2;
        changed.receive.noise_filter_profile = 1;
        let mut update = ptr::null_mut();
        assert_eq!(unsafe { prepare_update(&changed, &ports, &mut update) }, OK);
        for receive_owner in [true, false] {
            let apply = if receive_owner {
                apply_receive_update
            } else {
                apply_transmit_update
            };
            assert_eq!(unsafe { apply(ptr::null_mut(), update) }, INVALID_ARGUMENT);
            assert_eq!(
                unsafe { apply(session.0, ptr::null_mut()) },
                INVALID_ARGUMENT
            );
            let live = unsafe { &*session.0 };
            let candidate = unsafe { &(*update).candidate };
            let (live_busy, candidate_busy) = if receive_owner {
                (&live.receive_busy, &candidate.receive_busy)
            } else {
                (&live.transmit_busy, &candidate.transmit_busy)
            };
            live_busy.store(true, Ordering::Relaxed);
            assert_eq!(unsafe { apply(session.0, update) }, BUSY);
            live_busy.store(false, Ordering::Relaxed);
            candidate_busy.store(true, Ordering::Relaxed);
            assert_eq!(unsafe { apply(session.0, update) }, BUSY);
            candidate_busy.store(false, Ordering::Relaxed);
            assert_eq!(unsafe { apply(session.0, update) }, OK);
            assert_eq!(unsafe { apply(session.0, update) }, INVALID_ARGUMENT);
        }
        assert_eq!(processor.calls, 0);
        unsafe { destroy_update(update) };
        assert_eq!(session.receive(true).1, [0.0, 0.0, 0.25, 0.25]);
        assert_eq!(processor.calls, 1);
    }

    #[test]
    fn prepared_update_halves_apply_concurrently() {
        let config = valid_config();
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
            OK
        );
        let session_address = session.0 as usize;
        let update_address = update as usize;
        std::thread::scope(|scope| {
            let receive = scope.spawn(move || unsafe {
                apply_receive_update(
                    session_address as *mut Session,
                    update_address as *mut SessionUpdate,
                )
            });
            let transmit = scope.spawn(move || unsafe {
                apply_transmit_update(
                    session_address as *mut Session,
                    update_address as *mut SessionUpdate,
                )
            });
            assert_eq!(receive.join().unwrap(), OK);
            assert_eq!(transmit.join().unwrap(), OK);
        });
        unsafe { destroy_update(update) };
    }

    /// Own a prepared engine so every failing assertion still releases its buffers.
    struct TestSession(*mut Session);

    impl TestSession {
        fn new(config: &SessionConfig, ports: &SessionPorts) -> Self {
            let mut session = ptr::null_mut();
            assert_eq!(unsafe { create(config, ports, &mut session) }, OK);
            Self(session)
        }

        fn prepared(config: &SessionConfig, ports: &SessionPorts) -> Self {
            let session = Self::new(config, ports);
            assert_eq!(unsafe { warm(session.0) }, OK);
            session
        }

        fn receive(&self, keyed: bool) -> (c_int, [f32; 4], ReceiveResult) {
            let input = [0.25; 8];
            let mut output = [9.0; 4];
            let mut result = ReceiveResult::default();
            let controls = ReceiveInput {
                hardware_carrier: u32::from(keyed),
                ..ReceiveInput::default()
            };
            let status = unsafe {
                receive(
                    self.0,
                    input.as_ptr(),
                    output.as_mut_ptr(),
                    4,
                    &controls,
                    &mut result,
                )
            };
            (status, output, result)
        }

        fn transmit(&self, keyed: bool) -> (c_int, [f32; 8], TransmitResult) {
            self.transmit_ptt(keyed, keyed)
        }

        fn transmit_ptt(&self, key: bool, applied: bool) -> (c_int, [f32; 8], TransmitResult) {
            let mut output = [9.0; 8];
            let mut result = TransmitResult::default();
            let controls = TransmitInput {
                external_ptt_request: u32::from(key),
                physical_ptt_applied: u32::from(applied),
                render_admitted: 1,
                ..TransmitInput::default()
            };
            let status =
                unsafe { transmit(self.0, output.as_mut_ptr(), 4, &controls, &mut result) };
            (status, output, result)
        }

        fn snapshot(&self) -> Snapshot {
            let mut result = Snapshot::default();
            assert_eq!(unsafe { snapshot(self.0, &mut result) }, OK);
            result
        }
    }

    impl Drop for TestSession {
        fn drop(&mut self) {
            unsafe { destroy(self.0) };
        }
    }

    unsafe extern "C" fn test_warm(context: *mut c_void, _frames: u32) -> c_int {
        let context = unsafe { &mut *context.cast::<TestProcessor>() };
        context.calls += 1;
        -i32::from(context.fail)
    }

    #[derive(Default)]
    struct TestRing {
        sample: f32,
        result: ProgramRingResult,
        fail: bool,
    }

    unsafe extern "C" fn test_ring(
        context: *mut c_void,
        output: *mut f32,
        frames: u32,
        result: *mut ProgramRingResult,
    ) -> c_int {
        let ring = unsafe { &*context.cast::<TestRing>() };
        unsafe { slice::from_raw_parts_mut(output, frames as usize) }.fill(ring.sample);
        unsafe { result.write(ring.result) };
        -i32::from(ring.fail)
    }

    fn ring_port(ring: &mut TestRing) -> ProgramRingPort {
        ProgramRingPort {
            context: ptr::from_mut(ring).cast(),
            render_f32: Some(test_ring),
            warm: None,
        }
    }

    fn zero_settle_tx(
        ring: &mut TestRing,
        a: u32,
        b: u32,
    ) -> impl FnMut(f32, bool, bool) -> (u32, [f32; 8]) + '_ {
        let mut config = valid_config();
        config.transmit.output_a_route = a;
        config.transmit.output_b_route = b;
        config.transmit.tx_settle_time_ms = 0;
        config.tx_settle_grace_ms = 10_000;
        ring.result.preserve_timing = 1;
        let ports = SessionPorts {
            program_ring: ring_port(ring),
            ..Default::default()
        };
        let session = TestSession::prepared(&config, &ports);
        let source = ports.program_ring.context.cast::<TestRing>();
        move |sample, requested, physical| {
            // SAFETY: the borrowed test ring outlives these serialized callbacks.
            unsafe { (*source).sample = sample };
            let (status, pcm, result) = session.transmit_ptt(requested, physical);
            assert_eq!(status, OK);
            (result.logical_ptt, pcm)
        }
    }

    #[test]
    fn zero_settle_waits_for_initial_and_warm_physical_key_without_losing_pcm() {
        let mut ring = TestRing::default();
        let mut render = zero_settle_tx(&mut ring, 1, 1);

        for first in [0.25, -0.5] {
            // The whole clip ends before the actuator reports keyed.
            assert_eq!(render(first, true, false), (1, [0.0; 8]));
            assert_eq!(render(0.0, false, false), (1, [0.0; 8]));
            assert_eq!(render(0.0, false, true), (1, [first; 8]));

            // Finish the normal tail, then report an actual physical unkey.
            assert!((0..3_000).any(|_| {
                let (keyed, pcm) = render(0.0, false, true);
                assert_eq!(pcm, [0.0; 8]);
                keyed == 0
            }));
            assert_eq!(render(0.0, false, false), (0, [0.0; 8]));
        }
    }

    #[test]
    fn zero_settle_speaker_only_plays_despite_unconfirmed_logical_key() {
        for (a, b, expected) in [
            (0, 0, [0.0, 0.0]),
            (6, 0, [0.25, 0.0]),
            (0, 6, [0.0, 0.25]),
            (6, 6, [0.25, 0.25]),
        ] {
            let mut ring = TestRing::default();
            let mut render = zero_settle_tx(&mut ring, a, b);
            let (_, pcm) = render(0.25, true, false);
            assert!(pcm.chunks_exact(2).all(|frame| frame == expected));
        }
    }

    #[test]
    fn zero_settle_mixed_speaker_does_not_bypass_rf_key_confirmation() {
        for (a, b, rf) in [(6, 1, 1), (1, 6, 0)] {
            let mut ring = TestRing::default();
            let mut render = zero_settle_tx(&mut ring, a, b);
            let (keyed, pcm) = render(-0.25, true, false);
            assert_eq!(keyed, 1);
            assert!(pcm.chunks_exact(2).all(|frame| frame[rf] == 0.0));
            let (keyed, pcm) = render(0.0, false, true);
            assert_eq!(keyed, 1);
            assert!(pcm.chunks_exact(2).all(|frame| frame[rf] == -0.25));
        }
    }

    #[test]
    fn transmit_settle_preserves_a_short_programme_until_physical_key_has_settled() {
        let mut config = valid_config();
        config.transmit.tx_settle_time_ms = 1;
        let mut ring = TestRing {
            sample: 0.25,
            ..Default::default()
        };
        let ports = SessionPorts {
            program_ring: ring_port(&mut ring),
            ..Default::default()
        };
        let mut session = ptr::null_mut();
        assert_eq!(unsafe { create(&config, &ports, &mut session) }, OK);
        assert_eq!(unsafe { warm(session) }, OK);
        let mut pcm = [0.0; 32];
        let mut result = TransmitResult::default();
        let mut input = TransmitInput {
            external_ptt_request: 1,
            render_admitted: 1,
            ..Default::default()
        };
        assert_eq!(
            unsafe { transmit(session, pcm.as_mut_ptr(), 16, &input, &mut result) },
            OK
        );
        assert_eq!(result.logical_ptt, 1);
        assert_eq!(pcm, [0.0; 32]);

        input.external_ptt_request = 0;
        input.physical_ptt_applied = 1;
        unsafe {
            (*ports.program_ring.context.cast::<TestRing>()).sample = 0.0;
        }
        // A held callback has no DAC span, even after physical PTT is confirmed.
        input.render_admitted = 0;
        for _ in 0..4 {
            assert_eq!(
                unsafe { transmit(session, pcm.as_mut_ptr(), 16, &input, &mut result) },
                OK
            );
            assert_eq!(result.logical_ptt, 1);
            assert_eq!(pcm, [0.0; 32]);
        }
        input.render_admitted = 1;
        for _ in 0..3 {
            assert_eq!(
                unsafe { transmit(session, pcm.as_mut_ptr(), 16, &input, &mut result) },
                OK
            );
            assert_eq!(result.logical_ptt, 1);
            assert_eq!(pcm, [0.0; 32]);
        }
        assert_eq!(
            unsafe { transmit(session, pcm.as_mut_ptr(), 16, &input, &mut result) },
            OK
        );
        assert_eq!(result.logical_ptt, 1);
        assert_eq!(pcm, [0.25; 32]);
        // Ordinary transmitter finishing and receive-blanking timing still
        // belongs to the existing signaling state machine.
        for _ in 0..300 {
            assert_eq!(
                unsafe { transmit(session, pcm.as_mut_ptr(), 16, &input, &mut result) },
                OK
            );
            assert_eq!(pcm, [0.0; 32]);
            if result.logical_ptt == 0 {
                break;
            }
        }
        assert_eq!(result.logical_ptt, 0);
        unsafe { destroy(session) };
    }

    #[test]
    fn transmit_settle_reuses_the_queued_programme_ctcss_selection() {
        let mut config = valid_config();
        config.transmit.tx_settle_time_ms = 1;
        config.transmit.ctcss_transmit_enabled = 1;
        config.transmit.default_ctcss_frequency_tenths_hz = 1_000;
        config.transmit.mapped_ctcss_frequency_tenths_hz[4] = 1_230;
        let mut ring = TestRing {
            sample: 0.25,
            result: ProgramRingResult {
                ctcss_decoded_index: 4,
                receiver_keyed: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let ports = SessionPorts {
            program_ring: ring_port(&mut ring),
            ..Default::default()
        };
        let session = TestSession::prepared(&config, &ports);
        let mut pcm = [0.0; 32];
        let mut result = TransmitResult::default();
        let mut input = TransmitInput {
            external_ptt_request: 1,
            render_admitted: 1,
            ..Default::default()
        };
        assert_eq!(
            unsafe { transmit(session.0, pcm.as_mut_ptr(), 16, &input, &mut result) },
            OK
        );
        assert_eq!(result.selected_ctcss_tenths_hz, 1_230);
        assert_eq!(pcm, [0.0; 32]);

        input.external_ptt_request = 0;
        input.physical_ptt_applied = 1;
        unsafe {
            *ports.program_ring.context.cast::<TestRing>() = TestRing::default();
        }
        for _ in 0..3 {
            assert_eq!(
                unsafe { transmit(session.0, pcm.as_mut_ptr(), 16, &input, &mut result) },
                OK
            );
            assert_eq!(pcm, [0.0; 32]);
        }
        assert_eq!(
            unsafe { transmit(session.0, pcm.as_mut_ptr(), 16, &input, &mut result) },
            OK
        );
        assert_eq!(pcm, [0.25; 32]);
        assert_eq!(result.selected_ctcss_tenths_hz, 1_230);
    }

    #[test]
    fn transmit_settle_initialization_handles_queue_allocation_failure() {
        let mut config = valid_config();
        config.transmit.tx_settle_time_ms = 1;
        let frames = 1_001 * (NATIVE_SAMPLE_RATE_HZ / 1_000) as usize
            + config.maximum_transmit_frame_count as usize;
        let queue_bytes = frames * size_of::<crate::voice_catch_up::QueuedFrame>();
        assert_eq!(
            crate::vad::reject_allocation(queue_bytes, || create_result(&config)),
            INVALID_ARGUMENT
        );
    }

    #[test]
    fn transmit_settle_grace_defaults_for_old_records_and_updates_live() {
        let mut config = valid_config();
        config.struct_size = SESSION_CONFIG_PREFIX_SIZE as u32;
        config.transmit.tx_settle_time_ms = 1;
        let mut ring = TestRing {
            sample: 0.25,
            ..Default::default()
        };
        let ports = SessionPorts {
            program_ring: ring_port(&mut ring),
            ..Default::default()
        };
        let session = TestSession::prepared(&config, &ports);
        let (status, first, _) = session.transmit(true);
        assert_eq!(status, OK);
        assert_eq!(first, [0.0; 8]);
        let (status, _, _) = session.transmit(false);
        assert_eq!(status, OK);
        let (status, quick_rekey, _) = session.transmit(true);
        assert_eq!(status, OK);
        assert_eq!(quick_rekey, [0.25; 8]);

        config.struct_size = size_of::<SessionConfig>() as u32;
        config.tx_settle_grace_ms = 0;
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
            OK
        );
        assert_eq!(unsafe { apply_transmit_update(session.0, update) }, OK);
        unsafe { destroy_update(update) };
        let (status, same_key, _) = session.transmit(true);
        assert_eq!(status, OK);
        assert_eq!(same_key, [0.25; 8]);
        let (status, _, _) = session.transmit(false);
        assert_eq!(status, OK);
        let (status, delayed_rekey, _) = session.transmit(true);
        assert_eq!(status, OK);
        assert_eq!(delayed_rekey, [0.0; 8]);
    }

    #[test]
    fn transmit_settle_prepared_update_uses_the_new_delay() {
        let mut config = valid_config();
        let mut ring = TestRing {
            sample: 0.25,
            ..Default::default()
        };
        let ports = SessionPorts {
            program_ring: ring_port(&mut ring),
            ..Default::default()
        };
        let session = TestSession::prepared(&config, &ports);
        config.generation_id += 1;
        config.transmit.tx_settle_time_ms = 1;
        let mut update = ptr::null_mut();
        assert_eq!(
            unsafe { prepare_update(&config, &SessionPorts::default(), &mut update) },
            OK
        );
        assert_eq!(unsafe { apply_transmit_update(session.0, update) }, OK);
        unsafe { destroy_update(update) };

        let input = TransmitInput {
            external_ptt_request: 1,
            physical_ptt_applied: 1,
            render_admitted: 1,
            ..Default::default()
        };
        let mut pcm = [0.0; 32];
        let mut result = TransmitResult::default();
        for _ in 0..3 {
            assert_eq!(
                unsafe { transmit(session.0, pcm.as_mut_ptr(), 16, &input, &mut result) },
                OK
            );
            assert_eq!(pcm, [0.0; 32]);
        }
        assert_eq!(
            unsafe { transmit(session.0, pcm.as_mut_ptr(), 16, &input, &mut result) },
            OK
        );
        assert_eq!(pcm, [0.25; 32]);
    }

    #[test]
    fn create_validates_every_public_setup_boundary() {
        let edits: &[fn(&mut SessionConfig)] = &[
            |c| c.struct_size = 0,
            |c| c.abi_version = ABI_VERSION - 1,
            |c| c.receive.vad_mode = 3,
            |c| c.receive.vad_hang_ms = 32768,
            |c| c.receive.vad_external_delay = 2,
            |c| {
                c.receive.vad_external_delay = 1;
                c.receive.native_squelch_delay_frames = 1;
            },
            |c| {
                c.receive.vad_mode = 1;
                c.maximum_receive_frame_count = 4097;
            },
            |c| c.maximum_receive_frame_count = 0,
            |c| c.maximum_transmit_frame_count = 0,
            |c| c.publication_interval_ms = 0,
            |c| c.receive_channel = 2,
            |c| c.receive_input_gain = f32::NAN,
            |c| c.transmit.output_a_tone_gain = f32::INFINITY,
            |c| c.transmit.output_a_tone_bias = f32::NAN,
            |c| c.transmit.output_b_tone_gain = f32::INFINITY,
            |c| c.transmit.output_b_tone_bias = f32::NAN,
            |c| c.receive.ctcss_enabled = 2,
            |c| c.receive.dcs_enabled = 2,
            |c| c.receive.cpu_saver_enabled = 2,
            |c| c.receive.ctcss_decoder_gain = f32::NAN,
            |c| c.receive.ctcss_decoder_gain = -1.0,
            |c| c.receive.ctcss_decoder_gain = i32::MAX as f32,
            |c| c.receive.vox_threshold = i32::MAX,
            |c| c.qualification.carrier_source = 9,
            |c| c.qualification.subaudible_source = 7,
            |c| c.qualification.subaudible_override = 2,
            |c| c.qualification.advanced_transport = 2,
            |c| c.qualification.radio_duplex = 2,
            |c| c.receive.ctcss_relax = 2,
            |c| c.receive.dcs_inverted = 2,
            |c| c.transmit.ctcss_transmit_enabled = 2,
            |c| c.transmit.dcs_transmit_enabled = 2,
            |c| c.transmit.dcs_peak = 1.01,
            |c| c.transmit.ctcss_peak = f32::NAN,
            |c| c.transmit.tone_off_mode = 4,
            |c| c.transmit.dcs_turnoff_enabled = 2,
            |c| c.transmit.cpu_saver_enabled = 2,
            |c| c.transmit.output_b_route = 5,
            |c| c.transmit.tx_settle_time_ms = -1,
        ];
        for edit in edits {
            let mut config = valid_config();
            edit(&mut config);
            assert_eq!(create_result(&config), INVALID_ARGUMENT);
        }
        for edit in [
            (|c: &mut SessionConfig| c.native_sample_rate_hz = 8_000) as fn(&mut SessionConfig),
            |c| c.interleaved_channels = 1,
        ] {
            let mut config = valid_config();
            edit(&mut config);
            assert_eq!(create_result(&config), UNSUPPORTED);
        }
        let config = valid_config();
        let ports = SessionPorts::default();
        let mut output = ptr::null_mut();
        unsafe {
            assert_eq!(create(ptr::null(), &ports, &mut output), INVALID_ARGUMENT);
            assert_eq!(create(&config, ptr::null(), &mut output), INVALID_ARGUMENT);
            assert_eq!(create(&config, &ports, ptr::null_mut()), INVALID_ARGUMENT);
            let short_ports = SessionPorts {
                struct_size: 0,
                ..ports
            };
            assert_eq!(create(&config, &short_ports, &mut output), INVALID_ARGUMENT);
            destroy(ptr::null_mut());
        }
        for carrier in 0..=6 {
            for subaudible in 0..=6 {
                let mut config = valid_config();
                config.qualification.carrier_source = carrier;
                config.qualification.subaudible_source = subaudible;
                config.receive.vox_hang_ms = 50;
                assert_eq!(create_result(&config), OK);
            }
        }
        for mode in 0..=3 {
            let mut config = valid_config();
            config.transmit.tone_off_mode = mode;
            assert_eq!(create_result(&config), OK);
        }
        for enabled in [false, true] {
            let mut config = valid_config();
            config.receive.ctcss_enabled = u32::from(enabled);
            config.receive.dcs_enabled = u32::from(!enabled);
            config.receive.dcs_code = 0o023;
            assert_eq!(create_result(&config), OK);
        }
    }

    #[test]
    fn public_callbacks_reject_invalid_spans_and_reentrant_calls() {
        let session = TestSession::new(&valid_config(), &SessionPorts::default());
        let input = [0.25; 34];
        let mut rx = [9.0; 17];
        let mut tx = [9.0; 34];
        let mut rx_result = ReceiveResult::default();
        let mut tx_result = TransmitResult::default();
        let rx_controls = ReceiveInput::default();
        let tx_controls = TransmitInput::default();
        unsafe {
            assert_eq!(
                receive(
                    ptr::null_mut(),
                    input.as_ptr(),
                    rx.as_mut_ptr(),
                    1,
                    &rx_controls,
                    &mut rx_result
                ),
                INVALID_ARGUMENT
            );
            assert_eq!(
                transmit(
                    ptr::null_mut(),
                    tx.as_mut_ptr(),
                    1,
                    &tx_controls,
                    &mut tx_result
                ),
                INVALID_ARGUMENT
            );
            for (output, result, count) in [
                (ptr::null_mut(), &mut rx_result as *mut _, 1),
                (rx.as_mut_ptr(), ptr::null_mut(), 1),
                (rx.as_mut_ptr(), &mut rx_result as *mut _, 0),
            ] {
                assert_eq!(
                    receive(
                        session.0,
                        input.as_ptr(),
                        output,
                        count,
                        &rx_controls,
                        result
                    ),
                    INVALID_ARGUMENT
                );
            }
            assert_eq!(
                receive(
                    session.0,
                    ptr::null(),
                    rx.as_mut_ptr(),
                    1,
                    &rx_controls,
                    &mut rx_result
                ),
                INVALID_ARGUMENT
            );
            assert_eq!(
                receive(
                    session.0,
                    input.as_ptr(),
                    rx.as_mut_ptr(),
                    1,
                    ptr::null(),
                    &mut rx_result
                ),
                INVALID_ARGUMENT
            );
            for (output, controls, result, count) in [
                (
                    ptr::null_mut(),
                    &tx_controls as *const _,
                    &mut tx_result as *mut _,
                    1,
                ),
                (tx.as_mut_ptr(), &tx_controls, ptr::null_mut(), 1),
                (tx.as_mut_ptr(), ptr::null(), &mut tx_result, 1),
                (tx.as_mut_ptr(), &tx_controls, &mut tx_result, 0),
            ] {
                assert_eq!(
                    transmit(session.0, output, count, controls, result),
                    INVALID_ARGUMENT
                );
            }
            assert_eq!(session.receive(false).0, NOT_READY);
            assert_eq!(session.transmit(false).0, NOT_READY);
            assert_eq!(warm(ptr::null_mut()), INVALID_ARGUMENT);
            (*session.0).receive_busy.store(true, Ordering::Relaxed);
            assert_eq!(warm(session.0), BUSY);
            (*session.0).receive_busy.store(false, Ordering::Relaxed);
            (*session.0).transmit_busy.store(true, Ordering::Relaxed);
            assert_eq!(warm(session.0), BUSY);
            assert!(!(*session.0).receive_busy.load(Ordering::Relaxed));
            (*session.0).transmit_busy.store(false, Ordering::Relaxed);
            assert_eq!(warm(session.0), OK);
            assert_eq!(warm(session.0), OK);
            assert_eq!(
                receive(
                    session.0,
                    input.as_ptr(),
                    rx.as_mut_ptr(),
                    17,
                    &rx_controls,
                    &mut rx_result
                ),
                FRAME_COUNT_EXCEEDED
            );
            assert_eq!(
                transmit(session.0, tx.as_mut_ptr(), 17, &tx_controls, &mut tx_result),
                FRAME_COUNT_EXCEEDED
            );
            let bad_input = [f32::NAN; 2];
            assert_eq!(
                receive(
                    session.0,
                    bad_input.as_ptr(),
                    rx.as_mut_ptr(),
                    1,
                    &rx_controls,
                    &mut rx_result
                ),
                INVALID_ARGUMENT
            );
            (*session.0).receive_busy.store(true, Ordering::Relaxed);
            assert_eq!(session.receive(false).0, BUSY);
            (*session.0).receive_busy.store(false, Ordering::Relaxed);
            (*session.0).transmit_busy.store(true, Ordering::Relaxed);
            assert_eq!(session.transmit(false).0, BUSY);
            (*session.0).transmit_busy.store(false, Ordering::Relaxed);
            let invalid_controls = TransmitInput {
                forced_ctcss_tenths_hz: 1,
                ..tx_controls
            };
            assert_eq!(
                transmit(
                    session.0,
                    tx.as_mut_ptr(),
                    1,
                    &invalid_controls,
                    &mut tx_result
                ),
                INVALID_ARGUMENT
            );
        }
        assert_eq!(session.receive(true).0, OK);
        assert_eq!(session.transmit(true).0, OK);
    }

    #[test]
    fn warm_failures_are_retryable_for_every_processor_group() {
        for index in 0..9 {
            for warm_failure in [false, true] {
                let mut processor = TestProcessor {
                    fail: true,
                    ..TestProcessor::default()
                };
                let mut ports = SessionPorts::default();
                let port = ProcessorPort {
                    warm: warm_failure.then_some(test_warm),
                    ..test_port(&mut processor)
                };
                match index {
                    0 => ports.receive_deemphasis = port,
                    1 => ports.receive_filter = port,
                    2 => ports.receive_noise_reduction = port,
                    3 => ports.receive_dynamics = port,
                    4 => ports.receive_ctcss_notch[0] = port,
                    5 => ports.transmit_program = port,
                    6 => ports.transmit_dcs_normal_filter = port,
                    7 => ports.transmit_dcs_turnoff_filter = port,
                    8 => ports.receive_ctcss_tail_notch = port,
                    _ => unreachable!(),
                }
                let session = TestSession::new(&valid_config(), &ports);
                assert_eq!(unsafe { warm(session.0) }, PROVIDER_FAILED);
                // SAFETY: This retained port points to the live test-owned processor.
                unsafe { (*port.context.cast::<TestProcessor>()).fail = false };
                assert_eq!(unsafe { warm(session.0) }, OK);
            }
        }
        let mut processor = TestProcessor {
            fail: true,
            ..TestProcessor::default()
        };
        let ports = SessionPorts {
            program_ring: ProgramRingPort {
                context: ptr::from_mut(&mut processor).cast(),
                warm: Some(test_warm),
                ..ProgramRingPort::default()
            },
            ..SessionPorts::default()
        };
        let session = TestSession::new(&valid_config(), &ports);
        assert_eq!(unsafe { warm(session.0) }, PROVIDER_FAILED);
        processor.fail = false;
        assert_eq!(unsafe { warm(session.0) }, OK);
        assert_eq!(processor.calls, 2);
    }

    #[test]
    fn each_callback_provider_failure_is_silent_observable_and_retryable() {
        for index in 0..7 {
            let mut processor = TestProcessor::default();
            let mut ports = SessionPorts::default();
            let port = test_port(&mut processor);
            match index {
                0 => ports.receive_deemphasis = port,
                1 => ports.receive_filter = port,
                2 => ports.receive_noise_reduction = port,
                3 => ports.receive_dynamics = port,
                4 => ports.transmit_program = port,
                5 => ports.transmit_dcs_normal_filter = port,
                6 => ports.transmit_dcs_turnoff_filter = port,
                _ => unreachable!(),
            }
            let session = TestSession::prepared(&valid_config(), &ports);
            processor.fail = true;
            if index < 4 {
                let (status, output, _) = session.receive(true);
                assert_eq!((status, output), (PROVIDER_FAILED, [0.0; 4]));
            } else {
                let (status, output, _) = session.transmit(true);
                assert_eq!((status, output), (PROVIDER_FAILED, [0.0; 8]));
            }
            assert_eq!(session.snapshot().provider_failures, 1);
            let mut event = Event::default();
            let pop = if index < 4 {
                pop_receive_event
            } else {
                pop_transmit_event
            };
            assert_eq!(unsafe { pop(session.0, &mut event) }, 1);
            assert_eq!(event.kind, EventKind::ProviderFailure as u32);
            processor.fail = false;
            assert_eq!(
                if index < 4 {
                    session.receive(true).0
                } else {
                    session.transmit(true).0
                },
                OK
            );
        }
        let mut processor = TestProcessor {
            bias: f32::NAN,
            ..TestProcessor::default()
        };
        let mut output = [0.0; 2];
        assert_eq!(
            unsafe { run_processor(test_port(&mut processor), &[0.0; 2], &mut output) },
            Err(PROVIDER_FAILED)
        );
        assert_eq!(output, [0.0; 2]);
    }

    #[test]
    fn ring_validation_and_public_observers_preserve_actual_values() {
        let mut ring = TestRing {
            sample: 0.25,
            ..TestRing::default()
        };
        ring.result.observation = RingObservation {
            occupancy_frames: 120,
            reserve_frames: 20,
            target_frames: 60,
            capacity_frames: 240,
            ratio: 1.00001,
            underrun_samples: 3,
            overrun_samples: 4,
            concealment_samples: 5,
        };
        let ports = SessionPorts {
            program_ring: ring_port(&mut ring),
            ..SessionPorts::default()
        };
        let session = TestSession::prepared(&valid_config(), &ports);
        let (status, output, result) = session.transmit(true);
        assert_eq!(status, OK);
        assert_eq!(output, [0.25; 8]);
        assert_eq!(result.program_ring, ring.result.observation);
        assert_eq!(session.snapshot().program_ring, ring.result.observation);
        assert_eq!(session.receive(true).0, OK);
        let mut event = Event::default();
        unsafe {
            assert_eq!(
                snapshot(ptr::null(), &mut Snapshot::default()),
                INVALID_ARGUMENT
            );
            assert_eq!(snapshot(session.0, ptr::null_mut()), INVALID_ARGUMENT);
            for pop in [pop_receive_event, pop_transmit_event] {
                assert_eq!(pop(ptr::null(), &mut event), 0);
                assert_eq!(pop(session.0, ptr::null_mut()), 0);
                assert_eq!(pop(session.0, &mut event), 1);
                while pop(session.0, &mut event) != 0 {}
            }
        }
        for invalid in 0..6 {
            // SAFETY: The ring port retains this live test-owned ring for serialized calls.
            let ring = unsafe { &mut *ports.program_ring.context.cast::<TestRing>() };
            ring.fail = invalid == 0;
            ring.sample = if invalid == 1 { f32::NAN } else { 0.25 };
            ring.result.receiver_keyed = if invalid == 2 { 2 } else { 0 };
            ring.result.dcs_valid = if invalid == 3 { 2 } else { 0 };
            ring.result.ctcss_decoded_index = match invalid {
                4 => -2,
                5 => ctcss_client::TONE_COUNT as i32,
                _ => -1,
            };
            let (status, output, _) = session.transmit(true);
            assert_eq!((status, output), (PROVIDER_FAILED, [0.0; 8]));
        }
        assert_eq!(session.snapshot().provider_failures, 6);
    }

    #[test]
    fn meters_routes_delay_and_idle_noise_bypass_use_native_pcm() {
        assert_eq!(measure(&[]), (0.0, 0.0, 0));
        assert_eq!(measure_channel(&[], 0), (0.0, 0.0, 0));
        assert_eq!(measure_channel(&[1.0, 0.0, -1.0, 0.0], 0), (1.0, 1.0, 2));
        assert_eq!(
            route_sample(OutputRoute::Composite, 0.2, 0.1, 0.2, 1.0, 0.0),
            0.5
        );
        assert_eq!(
            route_sample(OutputRoute::AuxiliaryVoice, 0.2, 0.1, 0.2, 1.0, 0.0),
            0.2
        );
        let mut config = valid_config();
        config.receive.native_squelch_delay_frames = 2;
        config.receive.cpu_saver_enabled = 1;
        let mut processor = TestProcessor::default();
        let ports = SessionPorts {
            receive_noise_reduction: ProcessorPort {
                context: ptr::from_mut(&mut processor).cast(),
                bypass: Some(test_warm),
                ..ProcessorPort::default()
            },
            ..SessionPorts::default()
        };
        let session = TestSession::prepared(&config, &ports);
        assert_eq!(session.receive(true).1, [0.0, 0.0, 0.25, 0.25]);
        assert_eq!(session.receive(false).1, [0.0; 4]);
        assert_eq!(processor.calls, 2);
        // SAFETY: The retained noise-reduction port points to the live test processor.
        unsafe {
            (*ports
                .receive_noise_reduction
                .context
                .cast::<TestProcessor>())
            .fail = true
        };
        assert_eq!(session.receive(false).0, PROVIDER_FAILED);
        assert_eq!(session.receive(true).0, PROVIDER_FAILED);
        assert_eq!(session.snapshot().provider_failures, 2);
    }

    #[test]
    fn native_decode_selects_the_notch_before_dynamics_and_while_idle() {
        let mut config = valid_config();
        config.maximum_receive_frame_count = 960;
        config.receive.ctcss_enabled = 1;
        config.receive.ctcss_tone_mask = 1 << 11; // 100.0 Hz decoder.
        config.receive.cpu_saver_enabled = 1;
        config.qualification.subaudible_source = 1;
        let mut notch = TestProcessor::default();
        let mut ports = SessionPorts::default();
        ports.receive_ctcss_notch[11] = test_port(&mut notch);
        let session = TestSession::prepared(&config, &ports);
        let input: Vec<f32> = (0..960)
            .flat_map(|index| {
                let sample = (std::f32::consts::TAU * 100.0 * index as f32 / 48_000.0).sin() * 0.2;
                [sample, sample]
            })
            .collect();
        let mut output = [0.0; 960];
        let mut result = ReceiveResult::default();
        let mut controls = ReceiveInput {
            hardware_carrier: 1,
            hardware_subaudible: 1,
            ..ReceiveInput::default()
        };
        for _ in 0..100 {
            assert_eq!(
                unsafe {
                    receive(
                        session.0,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        960,
                        &controls,
                        &mut result,
                    )
                },
                OK
            );
            if result.ctcss_decoded_index == 11 {
                break;
            }
        }
        assert_eq!(result.ctcss_decoded_index, 11);
        assert!(notch.calls > 1);
        let calls = notch.calls;
        controls.hardware_subaudible = 0;
        assert_eq!(
            unsafe {
                receive(
                    session.0,
                    input.as_ptr(),
                    output.as_mut_ptr(),
                    960,
                    &controls,
                    &mut result,
                )
            },
            OK
        );
        assert_eq!(result.receiver_keyed, 0);
        assert_eq!(result.ctcss_decoded_index, 11);
        assert_eq!(notch.calls, calls + 1);
        controls.hardware_carrier = 0;
        assert_eq!(
            unsafe {
                receive(
                    session.0,
                    input.as_ptr(),
                    output.as_mut_ptr(),
                    960,
                    &controls,
                    &mut result,
                )
            },
            OK
        );
        assert_eq!(result.ctcss_decoded_index, -1);
        assert!(output.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn dsp_noise_gate_and_dcs_mode_process_native_spans() {
        let mut config = valid_config();
        config.maximum_receive_frame_count = 960;
        config.qualification.carrier_source = 1;
        config.receive.squelch_open_level = 2_000;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        let mut input = [0.0; 1920];
        let mut output = [0.0; 960];
        let mut result = ReceiveResult::default();
        let controls = ReceiveInput::default();
        let mut saw_open = false;
        let mut saw_closed = false;
        for block in 0..100 {
            for index in 0..960 {
                let sample = if block < 50 {
                    0.0
                } else {
                    (std::f32::consts::TAU * 8_000.0 * index as f32 / 48_000.0).sin() * 0.8
                };
                input[index * 2] = sample;
                input[index * 2 + 1] = sample;
            }
            assert_eq!(
                unsafe {
                    receive(
                        session.0,
                        input.as_ptr(),
                        output.as_mut_ptr(),
                        960,
                        &controls,
                        &mut result,
                    )
                },
                OK
            );
            let gates = unsafe { (*(*session.0).receive.get()).detector.carrier_gates() };
            saw_open |= gates.contains(&1);
            saw_closed |= gates.contains(&0);
        }
        assert!(saw_open && saw_closed);

        config.receive.dcs_enabled = 1;
        config.receive.dcs_code = 0o023;
        let dcs = TestSession::prepared(&config, &SessionPorts::default());
        assert_eq!(dcs.receive(false).0, OK);
    }

    #[test]
    fn tone_tail_finishes_then_arms_receiver_blanking_and_unkeys() {
        let mut config = valid_config();
        config.maximum_transmit_frame_count = 960;
        config.transmit.ctcss_transmit_enabled = 1;
        config.transmit.default_ctcss_frequency_tenths_hz = 1_000;
        config.transmit.ctcss_peak = 0.1;
        config.transmit.output_a_route = 3;
        config.transmit.output_b_route = 4;
        config.transmit.output_a_tone_gain = 1.0;
        config.transmit.tone_off_mode = 3;
        config.transmit.ctcss_turnoff_duration_ms = 20;
        config.transmit.ctcss_turnoff_tail_tone_hz = 55.0;
        config.transmit.receiver_blanking_ms = 20;
        let session = TestSession::prepared(&config, &SessionPorts::default());
        assert_eq!(session.transmit(false).1, [0.0; 8]);
        let mut output = [0.0; 1920];
        let mut result = TransmitResult::default();
        let mut controls = TransmitInput {
            external_ptt_request: 1,
            physical_ptt_applied: 1,
            render_admitted: 1,
            ..TransmitInput::default()
        };
        assert_eq!(
            unsafe { transmit(session.0, output.as_mut_ptr(), 960, &controls, &mut result) },
            OK
        );
        assert_eq!(result.logical_ptt, 1);
        assert_eq!(result.selected_ctcss_tenths_hz, 1_000);
        assert!(output.iter().step_by(2).any(|sample| *sample != 0.0));
        controls.external_ptt_request = 0;
        for _ in 0..20 {
            assert_eq!(
                unsafe { transmit(session.0, output.as_mut_ptr(), 960, &controls, &mut result) },
                OK
            );
            if result.logical_ptt == 0 {
                break;
            }
        }
        assert_eq!(result.logical_ptt, 0);
        let mut event = Event::default();
        let mut saw_blanking = false;
        while unsafe { pop_transmit_event(session.0, &mut event) } != 0 {
            saw_blanking |= event.kind == EventKind::ReceiverBlanking as u32;
        }
        assert!(saw_blanking);
        assert_eq!(session.receive(true).0, OK);
        assert_eq!(
            unsafe {
                (*session.0)
                    .shared
                    .receiver_blanking_ms
                    .load(Ordering::Relaxed)
            },
            0
        );
        assert!(matches!(OutputRoute::parse(0), Ok(OutputRoute::Disabled)));
    }
}

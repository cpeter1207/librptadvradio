# librptadvradio

`librptadvradio` is the portable, versioned radio engine shared by
rpt_advanced and USBRadioPlus adapters. It has no direct dependency on Asterisk,
ASL3, OSS, ALSA, PortAudio, Hamlib, HID, FFmpeg, or RNNoise.

ABI 5 owns one prepared runtime generation with independent serial receive and
transmit callbacks. Both callbacks accept bounded variable frame counts and
operate on normalized `f32` PCM at the fixed 48 kHz native rate. Setup copies
high-level radio policy, selects the engine's fixed detector profiles,
preallocates every workspace and event queue, and warms borrowed processing
objects before real-time work starts. Callback work performs no allocation,
locking, blocking, logging, or device I/O.

External FFmpeg graphs, RNNoise, and the rate-adjusting program ring are
represented by narrow borrowed ports. The session owns their ordering but not
their implementation or lifetime. Prepared per-tone CTCSS notch ports let the
session select the decoded tone without rebuilding a graph in real time.
Carrier sources include GPIO, parallel inputs, DSP noise squelch, VOX, and an
independent external snapshot. External snapshots must be marked valid.
A station with an external CTCSS indication can use `RPTADV_RADIO_SUBAUDIBLE_EXTERNAL` when the sized ABI-5 descriptor reaches `RPTADV_RADIO_DESCRIPTOR_QUALIFICATION_MIN_SIZE` and advertises `RPTADV_RADIO_FEATURE_EXTERNAL_TONE`. Pass the independent `RPTADV_RADIO_RECEIVE_EXTERNAL_TONE_VALID` and `RPTADV_RADIO_RECEIVE_EXTERNAL_TONE_PRESENT` receive bits for each block. Losing validity closes reception through this qualifier even when tone override is enabled. The control owner supplies the snapshot; the radio callback performs no device I/O.
Open carrier keeps receive available while still requiring the selected CTCSS
or DCS qualifier. CTCSS qualification follows the configured carrier source.
Half-duplex sessions close the managed receiver during transmit and retain raw
input measurements for diagnostics. A single configured DSP CTCSS tone is
qualified from unclipped baseband. Brief voice masking can retain an acquired
tone. A valid reverse burst or loss of carrier ends qualification.
Receive processing is returned to the adapter with qualification; ABI 5
intentionally has no direct software local repeat path. Transmit consumes only
the prepared program-ring port before native signaling and output routing.
Normal DCS NRZ and the DCS turn-off sine use distinct prepared shaping ports so
their established levels remain independent.

From alpha14, prepared actuator-free stations use `RPTADV_RADIO_OUTPUT_SPEAKER` (route 6) for
speaker channels. It renders the existing processed programme when playout is
admitted, independently of logical PTT, and adds no CTCSS, DCS or tone bias.
The station adapter disables physical key outputs, RF encode/tail and physical
settle/blanking for this plan. Existing routes 0–4 keep their keyed-span policy;
route 5 remains invalid. This additive selector keeps the ABI 5 record layouts,
descriptor operations and SONAME unchanged. Use a matching header, adapter and
renderer build: an older renderer rejects route 6 during setup.

From alpha17, an RF route requests PTT immediately and buffers the first
programme samples until the hardware confirms the key. Zero TX Settle
plays the queued audio on that confirmation. An additional configured
delay starts at confirmation. Speaker-only stations keep their independent
playout. On mixed outputs the shared programme waits for key confirmation
during a transmit request. The radio catches up on live voice using short,
waveform-aligned overlaps at 48 kHz. Programme spans marked with
`preserve_timing` keep their original samples and duration through the settle
queue, including spans with both voice and telemetry. Consumers that send this
marker must check `RPTADV_RADIO_FEATURE_PROGRAM_TIMING`.

The ABI 5 session configuration has a sized `tx_settle_grace_ms` tail.
Physical rekeys after an observed unkey shorter than that interval skip
the audio settle delay. First key-up and intervals at or beyond the grace
period use the full delay. An omitted tail defaults to 10000 ms, and an
explicit zero disables the grace period. Consumers that send the setting
must check `RPTADV_RADIO_FEATURE_TX_SETTLE_GRACE`.

ABI 5 replaces earlier granular migration operations.
Consumers must validate the descriptor and SONAME before creating a session.

An optional sized ABI 5 descriptor tail provides prepared Earshot speech-analysis
handles without creating a radio session. Each handle accepts mono source PCM
at a fixed 8–192 kHz rate and converts only its detector input to 16 kHz. Results
report instantaneous voice/probability and the last positive input-source sample
position. Callers retain their own VAD hangtime, manual key state, qualification,
pre-roll and programme conversion. Check
`RPTADV_RADIO_DESCRIPTOR_SPEECH_ANALYSIS_MIN_SIZE` before using the four operations;
prepare/destroy off audio and serialize process/reset on the source owner.
Radio links dynamically to `librptadvsquelch.so.2` for MICOR noise squelch and
VOX hold timing. Building requires `librptadvsquelch-dev` 0.1.0~alpha2-1 or
newer, and running requires `librptadvsquelch2` of the same minimum version.
The radio session creates its squelch handle during setup; audio callbacks only
advance the already prepared detector.
Radio also links dynamically to `librptadvctcss.so.2` for conditioned 8 kHz
CTCSS receive detection and 48 kHz tone generation. Building requires
`librptadvctcss-dev` 0.1.0~alpha2-1 or newer, and running requires
`librptadvctcss2` of the same minimum version. Separate receive and transmit
handles and operations are prepared during session setup; callback conditioning,
render policy, and timers remain in radio.
Radio links dynamically to `librptadvdcs.so.1` for 48 kHz stereo-left receive
decoding and mono transmit generation. Building requires `librptadvdcs-dev`
0.1.0~alpha1-1 or newer, and running requires `librptadvdcs1` of the same
minimum version. Receive and transmit handles are separate. Prepared transmit
updates copy the new code and polarity while preserving live phase and tail
timing; turn-off scheduling and output routing remain in radio.
The complete C contract is documented in
`include/rptadvradio/rptadvradio.h`.

Refresh the signed USBRadioPlus APT index and install `librptadvradio5`,
`librptadvsquelch2`, `librptadvctcss2`, and `librptadvdcs1` together.
Restart the controller or Asterisk after upgrading to load the installed
libraries.

Build the shared object with `make`. Run `make ci` for the complete local
quality gate.

## Speech qualification

- `off`: preserve the current receiver behavior, delay and cost; no SRC or neural prediction.
- `kerchunk`: retain every configured COS/CTCSS/DCS requirement. Block audio and receive admission until the first fresh speech decision in the RF-qualified burst, then latch admission until that qualification closes. A subsequent burst must detect its own speech.
- `on`: require speech activity or its hang, together with every enabled RF qualification. When RF requirements are absent, speech is the receive qualification; disabled audio, stale required snapshots, duplex, blanking and post-transmit guards still apply.
- Configurable `vad_hang_ms`, default 1000, measured on the native sample clock. RF loss closes admission immediately. With no RF requirement capable of ending a burst, Kerchunk uses On semantics and emits a configuration diagnostic.
- Existing configurations default to Off.

Earshot 1.2.2 belongs to the portable, released `librptadvradio` receive owner immediately after squelch. It consumes exact 256-sample 16 kHz analysis frames at threshold 0.5. Keep programme PCM at 48 kHz. Reuse the released samplerate ABI2 through the same neutral descriptor-client pattern as the existing squelch/CTCSS/DCS clients. No duplicate resampler, detector, hardware owner, PCM delay queue, or background inference thread.

Use a minimum 160 ms reserve only when VAD is active; preserve any larger configured squelch delay. The existing local PCM ring/delay remains the only audible delay line. Keep capture/render flowing while speech admission is pending; mute delivery until admission, retaining the bounded lookback. Never infer admission from PCM energy or the ring's real-sample count.

ASL analyzes undelayed squelch-qualified speech and uses its existing delay storage. When VAD is enabled, run the existing de-emphasis once before analysis/storage; invalidate delay contents on RF loss and mode/storage transitions. Preserve the exact original Off path. Standalone continues to disable the radio's internal delay and uses its controller-owned PCM ring.

Building requires Rust 1.87 or newer and `librptadv-samplerate-adapter-dev`
0.2.0~alpha2-1 or newer. Radio links to `librptadv_samplerate_adapter.so.2`;
the existing converter performs analysis conversion while programme PCM stays
at 48 kHz. The C receive configuration uses `vad_mode`, `vad_hang_ms`
(0 through 32767), and `vad_external_delay` (zero internal, one external).

## License

Project code is available under the GNU General Public License version 2 or, at
your option, any later version. See [COPYING](COPYING) and the
[Debian copyright notices](debian/copyright) for the bundled MIT notices.

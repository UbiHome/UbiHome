use base64::prelude::{Engine as _, BASE64_STANDARD};
use core::panic;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::Device;
use log::{debug, error, info, trace, warn};
use sendspin::audio::decode::{Decoder, FlacDecoder, OpusDecoder, PcmDecoder, PcmEndian};
use sendspin::audio::{AudioBuffer, AudioFormat, Codec, SyncedPlayer, SyncedPlayerConfig};
use sendspin::protocol::messages::{
    AudioFormatSpec, ClientState, Message, PlayerCommandType, PlayerState, PlayerV1Support,
};
use sendspin::sync::ClockSync;
use sendspin::ProtocolClientBuilder;
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{future::Future, pin::Pin, str};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::Sender;
use ubihome_core::internal::sensors::{UbiComponent, UbiMediaPlayer};
use ubihome_core::state::StateStore;
use ubihome_core::template_media_player;
use ubihome_core::with_base_entity_properties;
use ubihome_core::NoConfig;
use ubihome_core::{config_template, ChangedMessage, Module, PublishedMessage};

/// Type alias for the clock sync reference
type ClockSyncRef = Arc<parking_lot::Mutex<ClockSync>>;

/// Commands sent to the audio player thread
enum PlayerCommand {
    /// Enqueue an audio buffer for playback
    Enqueue(AudioBuffer),
    /// Clear the player buffer (stream continues, e.g. a seek)
    Clear,
    /// Tear down the player and release the audio device (stream truly
    /// ended, e.g. pause/stop or a lost connection)
    Stop,
    /// Initialize the player with the given format and clock sync
    Init(AudioFormat, ClockSyncRef),
    /// Set the player volume (0-100)
    SetVolume(u8),
    /// Mute or unmute the player
    SetMute(bool),
}

/// Whether the output keeps running after this stream error.
///
/// `SyncedPlayer` only exposes the error text, so this matches the messages
/// cpal uses for `ErrorKind::Xrun` and `ErrorKind::DeviceChanged`.
fn is_transient_stream_error(err: &str) -> bool {
    let err = err.to_lowercase();
    err == cpal::ErrorKind::Xrun.to_string().to_lowercase()
        || err.contains("device changed")
        || err.contains("route changed")
        || err.contains("does not support suspend/resume")
}

/// Decides when stream errors warrant recreating the audio output.
#[derive(Default)]
struct StreamErrorTracker {
    transient_count: u32,
    window_start: Option<Instant>,
}

impl StreamErrorTracker {
    /// A lone underrun/overrun is common (cpal/ALSA usually recover on their
    /// own) and not worth an audible stream teardown for. Only self-heal once
    /// such errors repeat within a short window, which is a sign the stream
    /// is actually stuck rather than hiccuping.
    const TRANSIENT_THRESHOLD: u32 = 3;
    const TRANSIENT_WINDOW: Duration = Duration::from_secs(30);

    /// Record an error and return whether the output must be recreated.
    ///
    /// Anything but a transient error does so right away: cpal reports a lost
    /// device or audio server only once and the stream stays silent after it.
    fn needs_recreate(&mut self, err: &str, now: Instant) -> bool {
        if !is_transient_stream_error(err) {
            return true;
        }
        match self.window_start {
            Some(start) if now.duration_since(start) <= Self::TRANSIENT_WINDOW => {
                self.transient_count += 1;
            }
            _ => {
                self.window_start = Some(now);
                self.transient_count = 1;
            }
        }
        warn!(
            "Audio stream error ({}/{} in {:?}): {}",
            self.transient_count,
            Self::TRANSIENT_THRESHOLD,
            Self::TRANSIENT_WINDOW,
            err
        );
        self.transient_count >= Self::TRANSIENT_THRESHOLD
    }
}

/// Enumerate the available audio hosts and pick the output device to use.
///
/// Enumeration runs fresh on every call, so devices that connect after
/// startup (e.g. a Bluetooth speaker) are picked up. When `output_id` is set,
/// the device with a matching id is selected; otherwise the first host's
/// default output device is used. Hosts that fail to enumerate are skipped, as
/// one broken audio backend must not prevent the others from being used.
fn resolve_output_device(output_id: Option<&str>) -> Option<Device> {
    let mut selected_device: Option<Device> = None;
    let available_hosts = cpal::available_hosts();

    for host_id in available_hosts {
        debug!("Host: {}", host_id.name());
        let host = match cpal::host_from_id(host_id) {
            Ok(host) => host,
            Err(e) => {
                warn!("Skipping audio host {}: {}", host_id.name(), e);
                continue;
            }
        };

        // Enumerate before considering the host's default device, so that a
        // broken host is never selected.
        let devices = match host.devices() {
            Ok(devices) => devices,
            Err(e) => {
                warn!("Skipping audio host {}: {}", host_id.name(), e);
                continue;
            }
        };

        if selected_device.is_none() {
            selected_device = host.default_output_device();
        }

        debug!("  Devices: ");
        for device in devices {
            let id = device
                .id() // id()
                .map_or("Unknown Id".to_string(), |id| id.to_string());
            let description = device
                .description() // description
                .map_or("Unknown description".to_string(), |d| d.to_string());
            debug!("  {id} - {description}");

            // Output configs
            if let Ok(conf) = device.default_output_config() {
                trace!("    Default output stream config:");
                trace!("      {conf:?}");
            }

            if let Ok(configs) = device.supported_output_configs() {
                trace!("    Supported output stream config:\n");
                for conf in configs {
                    trace!("      {conf:?}");
                }
            }

            if let Some(output_id) = output_id {
                if id == output_id {
                    selected_device = Some(device)
                }
            }
        }
    }

    selected_device
}

#[derive(Clone, Deserialize, Debug, Validate)]
#[garde(allow_unvalidated)]
pub struct SendspinConfig {
    pub server: Option<String>,
    pub bit_depth: Option<u8>,
    pub sample_rate: Option<u32>,
    /// ALSA buffer size in frames. Increase this on slow hardware (e.g. Raspberry Pi Zero W)
    /// to prevent buffer underruns ("Broken pipe" errors). At 48 kHz stereo,
    /// 4096 frames ≈ 85 ms. Default: system default (typically 512-1024 frames).
    pub buffer_size: Option<u32>,
    /// Milliseconds of audio to pre-buffer before starting playback. Default: 500.
    pub start_buffer_ms: Option<u64>,
    /// Audio codecs offered to the server, most preferred first. The server
    /// streams the first one it can encode. `pcm` is always appended as a
    /// fallback. Default: [flac, opus, pcm].
    /// `opus` needs far less bandwidth (useful on weak Wi-Fi), `flac` is lossless.
    pub codecs: Option<Vec<SendspinCodec>>,
}

/// Audio codec negotiated with the Sendspin server.
#[derive(Clone, Copy, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SendspinCodec {
    Pcm,
    Opus,
    Flac,
}

impl SendspinCodec {
    fn as_str(self) -> &'static str {
        match self {
            SendspinCodec::Pcm => "pcm",
            SendspinCodec::Opus => "opus",
            SendspinCodec::Flac => "flac",
        }
    }
}

/// Default codec preference: lossless FLAC, then low-bandwidth Opus, then raw PCM.
const DEFAULT_CODECS: [SendspinCodec; 3] =
    [SendspinCodec::Flac, SendspinCodec::Opus, SendspinCodec::Pcm];

/// Resolve the configured codec preference: drop duplicates (keeping the first
/// occurrence) and append PCM if missing, since the Sendspin spec requires
/// every player to support it.
fn resolve_codecs(configured: Option<&[SendspinCodec]>) -> Vec<SendspinCodec> {
    let mut codecs: Vec<SendspinCodec> = Vec::new();
    let requested = configured
        .filter(|c| !c.is_empty())
        .unwrap_or(&DEFAULT_CODECS);
    for codec in requested.iter().chain(std::iter::once(&SendspinCodec::Pcm)) {
        if !codecs.contains(codec) {
            codecs.push(*codec);
        }
    }
    codecs
}

template_media_player! {
    #[derive(Clone, Deserialize, Debug, Validate)]
    pub struct SendspinMediaPlayerConfig {
        /// ID of the output device (defaults to first device found).
        #[garde(skip)]
        pub output_id: Option<String>,
        /// Default playback volume (0-100) applied when the player is initialized.
        /// The server can still change it at runtime via volume commands. Default: 100.
        #[garde(range(min = 0, max = 100))]
        pub volume: Option<u8>,
        /// Whether the player starts muted. The server can still change it at
        /// runtime via mute commands. Default: false.
        #[garde(skip)]
        pub muted: Option<bool>,
    }
}

config_template!(
    sendspin,
    SendspinConfig,
    NoConfig,
    NoConfig,
    NoConfig,
    NoConfig,
    NoConfig,
    NoConfig,
    NoConfig,
    SendspinMediaPlayerConfig
);

/// Per-player settings resolved from a `media_player` entry, plus the fields
/// shared across all players from the global `sendspin` config.
struct PlayerRuntimeConfig {
    /// Entity id (map key) of the media_player this player belongs to; used
    /// to report state changes back to the rest of UbiHome.
    media_player_id: String,
    name: String,
    id: String,
    output_id: Option<String>,
    volume: u8,
    muted: bool,
    bit_depth: u8,
    sample_rate: u32,
    buffer_size: Option<u32>,
    start_buffer_ms: u64,
    codecs: Vec<SendspinCodec>,
    server: String,
}

/// Formats advertised to the server, in the order of `codecs` (most
/// preferred first; servers pick the first one they can encode).
fn supported_formats(
    codecs: &[SendspinCodec],
    sample_rate: u32,
    bit_depth: u8,
) -> Vec<AudioFormatSpec> {
    codecs
        .iter()
        .map(|&codec| AudioFormatSpec {
            codec: codec.as_str().to_string(),
            channels: 2,
            sample_rate,
            // Opus is always decoded from 16-bit-equivalent packets.
            bit_depth: if codec == SendspinCodec::Opus {
                16
            } else {
                bit_depth
            },
        })
        .collect()
}

/// Runs a single Sendspin player: connects to `cfg.server`, decodes audio and
/// plays it back, reconnecting with backoff until the module is torn down.
/// Never returns under normal operation; one of these runs per `media_player`
/// entry, all sharing the same `server`/`bit_depth`/`sample_rate`/`buffer_size`.
async fn run_player(cfg: PlayerRuntimeConfig, changed_tx: Sender<ChangedMessage>) {
    let PlayerRuntimeConfig {
        media_player_id,
        name,
        id,
        output_id,
        volume,
        muted,
        bit_depth,
        sample_rate,
        buffer_size,
        start_buffer_ms,
        codecs,
        server,
    } = cfg;

    // Enumerate devices once at startup so users can discover output ids from
    // the `Devices:` log lines. Only when debug logging is enabled, since the
    // authoritative selection happens per playback below.
    if log::log_enabled!(log::Level::Debug) {
        resolve_output_device(output_id.as_deref());
    }

    info!(
        "Player config: codecs=[{}], start_buffer={}ms",
        codecs
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        start_buffer_ms
    );

    // Create a channel for sending commands to the audio player thread.
    // The player thread outlives individual server connections, so it is
    // created once, before the reconnect loop.
    let (player_tx, player_rx) = std::sync::mpsc::channel::<PlayerCommand>();
    let thread_changed_tx = changed_tx.clone();
    let thread_media_player_id = media_player_id.clone();

    // Spawn a dedicated thread for audio playback (SyncedPlayer is not Send)
    std::thread::spawn(move || {
        // Throttle for both the initial `Init` failure and self-heal
        // recreation attempts, so a persistently unavailable device (e.g.
        // "device busy") doesn't spin the poll loop retrying every tick.
        const RECREATE_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);
        const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

        let mut synced_player: Option<SyncedPlayer> = None;
        // Volume/mute are software-controlled and can be changed before a
        // stream ever starts, so the desired values are tracked here and
        // applied whenever the player is (re-)initialized, rather than only
        // being accepted once a player already exists.
        let mut current_volume = volume;
        let mut current_muted = muted;
        // Format/clock sync of the current stream, kept so the player can be
        // recreated (on initial failure or self-heal) without waiting for a
        // fresh `Init` from the connection loop.
        let mut last_init: Option<(AudioFormat, ClockSyncRef)> = None;
        let mut stream_errors = StreamErrorTracker::default();
        // When the current player was created, to throttle recreation if a
        // backend accepts the stream but fails it again right away.
        let mut created_at: Option<Instant> = None;
        // Whether dropped audio was already logged for the current outage.
        let mut drop_reported = false;
        let mut next_recreate_attempt: Option<std::time::Instant> = None;
        // Whether a `playing: false` was sent for the current outage, so a
        // successful recreate knows to send the matching `playing: true`.
        // Kept separate from `next_recreate_attempt` because a self-heal
        // recreate can succeed on its very first attempt.
        let mut unavailable_reported = false;

        // Re-resolves the output device (so devices connected after startup,
        // e.g. Bluetooth, are used) and creates a new SyncedPlayer for it.
        let create_player =
            |fmt: AudioFormat, clock_sync: &ClockSyncRef, volume: u8, muted: bool| {
                let device = resolve_output_device(output_id.as_deref());
                match &device {
                    Some(d) => info!(
                        "Using device: {}",
                        d.id().map_or("Unknown Id".to_string(), |id| id.to_string())
                    ),
                    None => info!("No output device resolved; falling back to system default"),
                }
                SyncedPlayer::new(
                    fmt,
                    Arc::clone(clock_sync),
                    SyncedPlayerConfig {
                        device,
                        volume,
                        muted,
                        buffer_size,
                    },
                )
            };

        loop {
            match player_rx.recv_timeout(POLL_INTERVAL) {
                Ok(PlayerCommand::Init(fmt, clock_sync)) => {
                    // Tear down any previous stream before swapping formats;
                    // the block below (re)creates it uniformly.
                    synced_player = None;
                    last_init = Some((fmt, clock_sync));
                    stream_errors = StreamErrorTracker::default();
                    next_recreate_attempt = None;
                    unavailable_reported = false;
                    drop_reported = false;
                }
                Ok(PlayerCommand::Enqueue(buffer)) => {
                    if let Some(ref player) = synced_player {
                        player.enqueue(buffer);
                    } else if !drop_reported {
                        // Once per outage: chunks arrive many times a second.
                        drop_reported = true;
                        warn!("Audio output not available, dropping audio until it is");
                    }
                }
                Ok(PlayerCommand::Clear) => {
                    if let Some(ref player) = synced_player {
                        player.clear();
                    } else {
                        log::warn!("Player not initialized yet, cannot clear");
                    }
                }
                Ok(PlayerCommand::Stop) => {
                    // Dropping the player releases its cpal stream (and the
                    // underlying ALSA device). Leaving it alive here left an
                    // idle exclusive `hw:` device open: it produced periodic
                    // underrun clicks and made the next Init fail with
                    // "device busy" since the old stream was never closed.
                    if synced_player.take().is_some() {
                        debug!("Audio output stopped, device released");
                    }
                    last_init = None;
                    stream_errors = StreamErrorTracker::default();
                    next_recreate_attempt = None;
                    unavailable_reported = false;
                    drop_reported = false;
                }
                Ok(PlayerCommand::SetVolume(vol)) => {
                    current_volume = vol;
                    if let Some(ref mut player) = synced_player {
                        player.set_volume(vol);
                    }
                }
                Ok(PlayerCommand::SetMute(muted)) => {
                    current_muted = muted;
                    if let Some(ref mut player) = synced_player {
                        player.set_mute(muted);
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }

            // Check for a stream error reported since the last poll and
            // self-heal if the output is lost or stuck.
            if let Some(player) = &synced_player {
                if let Some(err) = player.take_error() {
                    if stream_errors.needs_recreate(&err, Instant::now()) {
                        warn!("Audio output failed, recreating it: {}", err);
                        synced_player = None;
                        stream_errors = StreamErrorTracker::default();
                        // In the past (retry immediately below) unless the
                        // player was only just created.
                        next_recreate_attempt = created_at.map(|at| at + RECREATE_RETRY_BACKOFF);
                        unavailable_reported = true;
                        let _ = thread_changed_tx.send(ChangedMessage::MediaPlayerStateChange {
                            key: thread_media_player_id.clone(),
                            playing: Some(false),
                            volume: None,
                            muted: None,
                        });
                    }
                }
            }

            // (Re)create the output if it's down and a stream is expected:
            // either the initial failure from `Init`, or a self-heal
            // triggered above.
            if synced_player.is_none() {
                if let Some((fmt, clock_sync)) = last_init.clone() {
                    let due = next_recreate_attempt
                        .map(|at| std::time::Instant::now() >= at)
                        .unwrap_or(true);
                    if due {
                        match create_player(fmt, &clock_sync, current_volume, current_muted) {
                            Ok(player) => {
                                debug!("Synced audio output initialized");
                                synced_player = Some(player);
                                created_at = Some(Instant::now());
                                next_recreate_attempt = None;
                                drop_reported = false;
                                if unavailable_reported {
                                    unavailable_reported = false;
                                    let _ = thread_changed_tx.send(
                                        ChangedMessage::MediaPlayerStateChange {
                                            key: thread_media_player_id.clone(),
                                            playing: Some(true),
                                            volume: None,
                                            muted: None,
                                        },
                                    );
                                }
                            }
                            Err(e) => {
                                error!("Failed to create synced output: {}", e);
                                next_recreate_attempt =
                                    Some(std::time::Instant::now() + RECREATE_RETRY_BACKOFF);
                            }
                        }
                    }
                }
            }
        }
        debug!("Audio player thread exited");
    });

    // Reconnect loop: a Sendspin connection can drop silently (server
    // restart, network blip, idle timeout). Reconnect with exponential
    // backoff instead of exiting the module, which would drop this player
    // until UbiHome is restarted.
    let initial_backoff = std::time::Duration::from_secs(1);
    let max_backoff = std::time::Duration::from_secs(600);
    // A connection must stay up at least this long to be treated as stable.
    // Connections that drop sooner keep escalating the backoff, so a server
    // that accepts the connection and then drops the session immediately is
    // not reconnected roughly once per second.
    let stable_connection = std::time::Duration::from_secs(10);
    let mut backoff = initial_backoff;
    // Whether a player has ever been initialized. Used to avoid clearing a
    // player that does not exist yet (e.g. on the very first connection).
    let mut player_ever_initialized = false;

    loop {
        info!("Connecting to Sendspin server at {}...", server);
        let test = ProtocolClientBuilder::builder()
            .client_id(id.clone())
            .name(name.clone())
            .player_v1_support(PlayerV1Support {
                supported_formats: supported_formats(&codecs, sample_rate, bit_depth),
                buffer_capacity: 50 * 1024 * 1024, // 50 MB
                supported_commands: vec!["volume".to_string(), "mute".to_string()],
            })
            .initial_player_state(PlayerState {
                volume: Some(volume),
                muted: Some(muted),
                static_delay_ms: Some(0),
                supported_commands: None,
                min_buffer_ms: None,
                required_lead_time_ms: None,
            })
            .build();

        let client = match test.connect(&server).await {
            Ok(client) => client,
            Err(e) => {
                error!(
                    "Failed to connect to Sendspin server at {}: {}. Retrying in {:?}",
                    server, e, backoff
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(max_backoff);
                continue;
            }
        };
        info!("Connected to Sendspin server at {}", server);
        let connected_at = std::time::Instant::now();

        let conn = client.split();
        let mut message_rx = conn.messages;
        let mut audio_rx = conn.audio;
        let clock_sync = conn.clock_sync;
        let sender = conn.sender;
        let _guard = conn.guard;

        info!("Waiting for stream to start...");

        // Release any player left over from a previous connection. Skip it
        // until a player exists, otherwise this warns on every startup.
        if player_ever_initialized {
            let _ = player_tx.send(PlayerCommand::Stop);
        }

        // Message handling variables (reset for each connection)
        let mut decoder: Option<Box<dyn Decoder + Send>> = None;
        let mut audio_format: Option<AudioFormat> = None;
        let mut endian_locked: Option<PcmEndian> = None; // Auto-detect on first chunk
        let mut buffered_duration_us: u64 = 0; // Track buffered audio duration in microseconds
        let mut playback_started = false; // Track if we've started playback
        let mut first_chunk_logged = false; // Track if we've logged the first chunk
        let mut player_initialized = false; // Track if player has been initialized

        loop {
            // Process messages and audio chunks concurrently
            tokio::select! {
                Some(msg) = message_rx.recv() => {
                    match msg {
                        Message::StreamStart(stream_start) => {
                            if let Some(ref player_config) = stream_start.player {
                                debug!(
                                    "Stream starting: codec='{}' {}Hz {}ch {}bit",
                                    player_config.codec,
                                    player_config.sample_rate,
                                    player_config.channels,
                                    player_config.bit_depth
                                );

                                // Tear down the previous stream's decoder first so a
                                // rejected stream/start leaves "no decoder, no format".
                                decoder = None;
                                audio_format = None;
                                endian_locked = None;

                                let codec = match player_config.codec.as_str() {
                                    "pcm" => Codec::Pcm,
                                    "opus" => Codec::Opus,
                                    "flac" => Codec::Flac,
                                    other => {
                                        error!("Unsupported codec '{}' - only 'pcm', 'opus' and 'flac' are supported", other);
                                        continue;
                                    }
                                };

                                if player_config.bit_depth != 16 && player_config.bit_depth != 24 {
                                    error!("Unsupported bit depth {} - only 16 or 24-bit supported", player_config.bit_depth);
                                    continue;
                                }

                                // Codec header arrives base64-encoded (for FLAC: the
                                // fLaC marker plus the STREAMINFO block).
                                let codec_header: Option<Vec<u8>> = match player_config.codec_header.as_deref() {
                                    Some(b64) => match BASE64_STANDARD.decode(b64) {
                                        Ok(header) => Some(header),
                                        Err(e) => {
                                            error!("Invalid base64 codec header: {}", e);
                                            continue;
                                        }
                                    },
                                    None => None,
                                };

                                decoder = match codec {
                                    // PCM decoder is created on the first chunk, after
                                    // endianness is locked in.
                                    Codec::Pcm => None,
                                    Codec::Opus => match OpusDecoder::new(player_config.sample_rate, player_config.channels) {
                                        Ok(opus) => Some(Box::new(opus)),
                                        Err(e) => {
                                            error!("Invalid Opus stream format: {}", e);
                                            continue;
                                        }
                                    },
                                    Codec::Flac => match codec_header.as_deref() {
                                        Some(header) => match FlacDecoder::with_header(header) {
                                            Ok(flac) => Some(Box::new(flac)),
                                            Err(e) => {
                                                error!("Invalid FLAC codec header: {}", e);
                                                continue;
                                            }
                                        },
                                        None => Some(Box::new(FlacDecoder::new())),
                                    },
                                    Codec::Mp3 => unreachable!(),
                                };

                                audio_format = Some(AudioFormat {
                                    codec,
                                    sample_rate: player_config.sample_rate,
                                    channels: player_config.channels,
                                    bit_depth: player_config.bit_depth,
                                    codec_header,
                                });
                                buffered_duration_us = 0; // Reset on new stream
                                playback_started = false;
                                first_chunk_logged = false; // Reset for new stream
                                if codec == Codec::Pcm {
                                    debug!("Waiting for first audio chunk to auto-detect endianness...");
                                } else {
                                    debug!("Decoder ready, waiting for audio chunks...");
                                }

                                let _ = changed_tx.send(ChangedMessage::MediaPlayerStateChange {
                                    key: media_player_id.clone(),
                                    playing: Some(true),
                                    volume: None,
                                    muted: None,
                                });
                            } else {
                                debug!("Received stream/start without player config");
                            }
                        }
                        Message::ServerTime(server_time) => {
                            // Get t4 (client receive time) in Unix microseconds
                            let t4 = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap()
                                .as_micros() as i64;

                            // Update clock sync with all four timestamps
                            let t1 = server_time.client_transmitted;
                            let t2 = server_time.server_received;
                            let t3 = server_time.server_transmitted;

                            clock_sync.lock().update(t1, t2, t3, t4);

                            // Log sync quality
                            let sync = clock_sync.lock();
                            if let Some(rtt) = sync.rtt_micros() {
                                let quality = sync.quality();
                                debug!(
                                    "Clock sync updated: RTT={:.2}ms, quality={:?}",
                                    rtt as f64 / 1000.0,
                                    quality
                                );
                            }
                        }
                        Message::StreamEnd(stream_end) => {
                            debug!("Stream ended: {:?}", stream_end.roles);
                            let _ = player_tx.send(PlayerCommand::Stop);
                            buffered_duration_us = 0;
                            playback_started = false;
                            first_chunk_logged = false;
                            player_initialized = false;

                            let _ = changed_tx.send(ChangedMessage::MediaPlayerStateChange {
                                key: media_player_id.clone(),
                                playing: Some(false),
                                volume: None,
                                muted: None,
                            });
                        }
                        Message::StreamClear(stream_clear) => {
                            debug!("Stream cleared: {:?}", stream_clear.roles);
                            let _ = player_tx.send(PlayerCommand::Clear);
                            buffered_duration_us = 0;
                            playback_started = false;
                            first_chunk_logged = false;
                            player_initialized = false;

                            let _ = changed_tx.send(ChangedMessage::MediaPlayerStateChange {
                                key: media_player_id.clone(),
                                playing: Some(false),
                                volume: None,
                                muted: None,
                            });
                        }
                        Message::ServerCommand(cmd) => {
                            // Volume/mute are software-controlled (see PlayerCommand::SetVolume/
                            // SetMute) and don't require a live player, so these are handled
                            // regardless of `player_initialized`.
                            match cmd.player {
                                None => {
                                    log::warn!("Received server command without player field: {:?}", cmd);
                                    continue;
                                }
                                Some(player) => {
                                    match player.command {
                                        PlayerCommandType::Volume => {
                                            match player.volume {
                                                None => {
                                                    log::warn!("Received server command without volume field");
                                                }
                                                Some(vol) => {
                                                    info!("Setting player volume to {}", vol);
                                                    let _ = player_tx.send(PlayerCommand::SetVolume(vol));
                                                    let _ = changed_tx.send(ChangedMessage::MediaPlayerStateChange {
                                                        key: media_player_id.clone(),
                                                        playing: None,
                                                        volume: Some(vol as f32),
                                                        muted: None,
                                                    });
                                                    if let Err(e) = sender.send_message(Message::ClientState(
                                                        ClientState {
                                                            state: None,
                                                            player: Some(PlayerState {
                                                                volume: Some(vol),
                                                                muted: None,
                                                                static_delay_ms: None,
                                                                supported_commands: None,
                                                                required_lead_time_ms: None,
                                                                min_buffer_ms: None
                                                            }),
                                                        }
                                                    )).await {
                                                        warn!("Failed to send volume state to server: {}", e);
                                                    }
                                                }
                                            }
                                        }
                                        PlayerCommandType::Mute => {
                                            match player.mute {
                                                None => {
                                                    log::warn!("Received server command without muted field");
                                                }
                                                Some(mute) => {
                                                    log::info!("Received mute command: {}", mute);
                                                    let _ = player_tx.send(PlayerCommand::SetMute(mute));
                                                    let _ = changed_tx.send(ChangedMessage::MediaPlayerStateChange {
                                                        key: media_player_id.clone(),
                                                        playing: None,
                                                        volume: None,
                                                        muted: Some(mute),
                                                    });
                                                    if let Err(e) = sender.send_message(Message::ClientState(
                                                        ClientState {
                                                            state: None,
                                                            player: Some(PlayerState {
                                                                volume: None,
                                                                muted: Some(mute),
                                                                static_delay_ms: None,
                                                                supported_commands: None,
                                                                required_lead_time_ms: None,
                                                                min_buffer_ms: None
                                                            }),
                                                        }
                                                    )).await {
                                                        warn!("Failed to send mute state to server: {}", e);
                                                    }
                                                }
                                            }
                                        }
                                        _ => {
                                            debug!("Received unsupported server command: {:?}", player.command);
                                            continue;
                                        }
                                    }

                                }
                            }
                        }
                        _ => {
                            debug!("Received message: {:?}", msg);
                        }
                    }
                }
                Some(chunk) = audio_rx.recv() => {
                    // Log first chunk bytes for diagnostics
                    if !first_chunk_logged {
                        let preview_len = chunk.data.len().min(32);
                        let hex_string = chunk.data[..preview_len]
                            .iter()
                            .map(|b| format!("{:02X}", b))
                            .collect::<Vec<_>>()
                            .join(" ");
                        debug!("First {} bytes (hex): {}", preview_len, hex_string);
                        first_chunk_logged = true;
                    }

                    if let Some(fmt) = audio_format.as_ref().filter(|f| f.codec == Codec::Pcm) {
                        // Frame sanity check (raw PCM only)
                        let bytes_per_sample = match fmt.bit_depth {
                            16 => 2,
                            24 => 3,
                            _ => {
                                error!("Unsupported bit depth: {}", fmt.bit_depth);
                                continue;
                            }
                        } as usize;
                        let frame_size = bytes_per_sample * fmt.channels as usize;

                        if chunk.data.len() % frame_size != 0 {
                            error!(
                                "BAD FRAME: {} bytes not multiple of frame size {} ({}-bit, {}ch)",
                                chunk.data.len(), frame_size, fmt.bit_depth, fmt.channels
                            );
                            continue; // Don't decode garbage
                        }

                        // One-time endianness setup on first chunk
                        // Per spec: macOS and most systems use Little-Endian PCM
                        // Only use Big-Endian if explicitly signaled by server
                        if endian_locked.is_none() {
                            // Default to Little-Endian (standard for macOS/Windows/Linux)
                            let endian = PcmEndian::Little;
                            endian_locked = Some(endian);
                            decoder = Some(Box::new(PcmDecoder::with_endian(fmt.bit_depth, endian)));
                            debug!("Using Little-Endian PCM (standard for modern systems)");
                        }
                    }

                    if let (Some(ref dec), Some(ref fmt)) = (&decoder, &audio_format) {
                        match dec.decode(&chunk.data) {
                            Ok(samples) => {
                                // Calculate chunk duration in microseconds
                                // samples.len() includes all channels
                                let frames = samples.len() / fmt.channels as usize;
                                let duration_micros = (frames as u64 * 1_000_000) / fmt.sample_rate as u64;
                                // Track buffered duration
                                buffered_duration_us += duration_micros;

                                // Check if we've buffered enough to start playback
                                if !playback_started && buffered_duration_us >= start_buffer_ms * 1000 {
                                    playback_started = true;
                                    debug!(
                                        "Prebuffering complete ({:.1}ms buffered), starting playback!",
                                        buffered_duration_us as f64 / 1000.0
                                    );
                                }

                                if !player_initialized {
                                    let _ = player_tx.send(PlayerCommand::Init(
                                        fmt.clone(),
                                        Arc::clone(&clock_sync),
                                    ));
                                    player_initialized = true;
                                    player_ever_initialized = true;
                                }

                                let buffer = AudioBuffer {
                                    timestamp: chunk.timestamp,
                                    samples,
                                    format: fmt.clone(),
                                };
                                let _ = player_tx.send(PlayerCommand::Enqueue(buffer));
                            }
                            Err(e) => {
                                error!("Decode error: {}", e);
                            }
                        }
                    }
                }
                else => {
                    // Both channels closed: the connection dropped, so
                    // leave the inner loop to reconnect.
                    debug!("Message and audio channels closed; reconnecting");
                    break;
                }
            }
        }

        // Reset the backoff only if the connection stayed up long enough to
        // be considered stable, so a brief blip reconnects quickly while a
        // connection that drops immediately keeps backing off.
        if connected_at.elapsed() >= stable_connection {
            backoff = initial_backoff;
        }
        warn!(
            "Sendspin connection to {} closed; reconnecting in {:?}",
            server, backoff
        );
        if player_ever_initialized {
            let _ = player_tx.send(PlayerCommand::Stop);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(max_backoff);
    }
}

#[derive(Clone, Debug)]
pub struct UbiHomePlatform {
    config: CoreConfig,
    pub sendspin_config: SendspinConfig,
}

impl Module for UbiHomePlatform {
    fn new(config_string: &str, config_path: &str) -> Result<Self, String> {
        let config =
            ubihome_core::validation::validate_config::<CoreConfig>(config_string, config_path)?;

        let sendspin_config = config.sendspin.clone();
        Ok(UbiHomePlatform {
            config,
            sendspin_config,
        })
    }

    fn components(&mut self) -> Vec<UbiComponent> {
        self.config
            .media_player
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|(id, cfg)| {
                UbiComponent::MediaPlayer(UbiMediaPlayer {
                    platform: "sendspin".to_string(),
                    icon: cfg.icon,
                    name: cfg.name.unwrap_or_default(),
                    internal: cfg.internal,
                    id,
                    entity_category: cfg.entity_category,
                    on_play: cfg.on_play,
                    on_pause: cfg.on_pause,
                    on_volume_change: cfg.on_volume_change,
                    on_mute_change: cfg.on_mute_change,
                })
            })
            .collect()
    }

    fn run(
        &self,
        sender: Sender<ChangedMessage>,
        mut _receiver: Receiver<PublishedMessage>,
        _state: StateStore,
    ) -> Pin<Box<dyn Future<Output = Result<(), Box<dyn std::error::Error>>> + Send + 'static>>
    {
        let bit_depth = self.sendspin_config.bit_depth.unwrap_or(16);
        let sample_rate = self.sendspin_config.sample_rate.unwrap_or(48000);
        let buffer_size = self.sendspin_config.buffer_size;
        let start_buffer_ms = self.sendspin_config.start_buffer_ms.unwrap_or(500);
        let codecs = resolve_codecs(self.sendspin_config.codecs.as_deref());

        let media_players: Vec<(String, SendspinMediaPlayerConfig)> = self
            .config
            .media_player
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect();

        let server = if let Some(s) = self.sendspin_config.server.clone() {
            info!("Using configured Sendspin server at {}", s);
            s
        } else {
            use mdns_sd::{ServiceDaemon, ServiceEvent};
            // Create a daemon
            let mdns = ServiceDaemon::new().expect("Failed to create daemon");
            let mut mdns_found_server = None;
            let service_type = "_sendspin-server._tcp.local.";
            // Browse for sendspin servers
            let receiver = mdns.browse(service_type).expect("Failed to browse");
            while let Ok(event) = receiver.recv() {
                if let ServiceEvent::ServiceResolved(resolved) = event {
                    info!("Resolved a new service: {:?}", resolved);
                    let path = resolved
                        .txt_properties
                        .get_property_val("path")
                        .and_then(|opt_v| opt_v.and_then(|v| str::from_utf8(v).ok()))
                        .unwrap_or("");
                    let address = resolved.get_addresses().iter().next();

                    if let Some(addr) = address {
                        let server = format!("ws://{}:{}{}", addr, resolved.get_port(), path);
                        info!("Using Sendspin server at {}", server);
                        mdns_found_server = Some(server);
                        break;
                    } else {
                        info!("No address found for resolved service.");
                        continue;
                    }
                }
            }
            if let Some(mdns_servier) = mdns_found_server {
                mdns_servier
            } else {
                panic!("No Sendspin server found via mDNS");
            }
        };

        Box::pin(async move {
            if media_players.is_empty() {
                warn!("No media_player entries configured for sendspin; nothing to do.");
                return Ok(());
            }

            let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
            for (key, player_cfg) in media_players {
                let name = player_cfg.name.clone().unwrap_or_else(|| key.clone());
                let id = player_cfg.id.clone().unwrap_or_else(|| key.clone());
                let runtime_cfg = PlayerRuntimeConfig {
                    media_player_id: key,
                    name,
                    id,
                    output_id: player_cfg.output_id.clone(),
                    volume: player_cfg.volume.unwrap_or(100),
                    muted: player_cfg.muted.unwrap_or(false),
                    bit_depth,
                    sample_rate,
                    buffer_size,
                    start_buffer_ms,
                    codecs: codecs.clone(),
                    server: server.clone(),
                };
                let changed_tx = sender.clone();
                tasks.spawn(run_player(runtime_cfg, changed_tx));
            }

            // Each player runs forever under normal operation (its own reconnect
            // loop absorbs connection drops), so this only returns once every
            // player task has ended - which only happens if one of them panics.
            while let Some(res) = tasks.join_next().await {
                if let Err(join_error) = res {
                    error!("Sendspin player task terminated abnormally: {}", join_error);
                    return Err(format!(
                        "Sendspin player task terminated abnormally: {}",
                        join_error
                    )
                    .into());
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lost_backend_recreates_output_on_first_error() {
        use cpal::{Error, ErrorKind};
        for err in [
            Error::with_message(ErrorKind::StreamInvalidated, "PulseAudio disconnected"),
            Error::with_message(ErrorKind::DeviceNotAvailable, "default device removed"),
            Error::new(ErrorKind::DeviceNotAvailable),
            Error::new(ErrorKind::HostUnavailable),
        ] {
            assert!(
                StreamErrorTracker::default().needs_recreate(&err.to_string(), Instant::now()),
                "{err} should recreate the output"
            );
        }
    }

    #[test]
    fn test_transient_errors_recreate_output_only_when_repeated() {
        use cpal::{Error, ErrorKind};
        let xrun = Error::new(ErrorKind::Xrun).to_string();
        let changed =
            Error::with_message(ErrorKind::DeviceChanged, "Default device changed").to_string();
        let start = Instant::now();

        let mut errors = StreamErrorTracker::default();
        assert!(!errors.needs_recreate(&xrun, start));
        assert!(!errors.needs_recreate(&changed, start + Duration::from_secs(1)));
        assert!(errors.needs_recreate(&xrun, start + Duration::from_secs(2)));

        // Isolated errors never add up.
        let mut errors = StreamErrorTracker::default();
        for i in 0..10 {
            assert!(!errors.needs_recreate(&xrun, start + Duration::from_secs(31 * i)));
        }
    }

    #[test]
    fn test_media_player_config_parsing() {
        let config = r#"
ubihome:
  name: "Test Media Player Config"

sendspin: {}

media_player:
  - platform: sendspin
    name: "Living Room Speaker"
    id: living_room_speaker
    output_id: "alsa:hw:CARD=Dummy,DEV=0"
    volume: 42
    muted: true
    on_play:
      then:
        - switch.turn_on: office_light
    on_pause:
      then:
        - switch.turn_off: office_light
    on_volume_change:
      then:
        - button.press: chime
    on_mute_change:
      then:
        - button.press: chime
"#;

        let module = UbiHomePlatform::new(config, "config.yml");
        assert!(
            module.is_ok(),
            "Sendspin module should parse media_player config successfully: {:?}",
            module.err()
        );

        let module = module.unwrap();
        let media_player = module
            .config
            .media_player
            .as_ref()
            .expect("media_player should be configured")
            .get("living_room_speaker")
            .expect("Should contain 'living_room_speaker' media_player");
        assert_eq!(
            media_player.output_id.as_deref(),
            Some("alsa:hw:CARD=Dummy,DEV=0")
        );
        assert_eq!(media_player.volume, Some(42));
        assert_eq!(media_player.muted, Some(true));
        assert!(media_player.on_play.is_some(), "on_play should be set");
        assert!(media_player.on_pause.is_some(), "on_pause should be set");
        assert!(
            media_player.on_volume_change.is_some(),
            "on_volume_change should be set"
        );
        assert!(
            media_player.on_mute_change.is_some(),
            "on_mute_change should be set"
        );
    }

    #[test]
    fn test_media_player_config_minimal() {
        let config = r#"
ubihome:
  name: "Test Media Player Minimal"

sendspin: {}

media_player:
  - platform: sendspin
    name: "Living Room Speaker"
"#;

        let module = UbiHomePlatform::new(config, "config.yml");
        assert!(
            module.is_ok(),
            "Sendspin module should parse minimal media_player config successfully: {:?}",
            module.err()
        );

        let module = module.unwrap();
        let media_player = module
            .config
            .media_player
            .as_ref()
            .expect("media_player should be configured")
            .get("living_room_speaker")
            .expect("Should contain 'living_room_speaker' media_player");
        assert!(media_player.output_id.is_none());
        assert!(media_player.volume.is_none());
        assert!(media_player.muted.is_none());
        assert!(
            media_player.on_play.is_none(),
            "on_play should default to None"
        );
        assert!(
            media_player.on_pause.is_none(),
            "on_pause should default to None"
        );
        assert!(
            media_player.on_volume_change.is_none(),
            "on_volume_change should default to None"
        );
        assert!(
            media_player.on_mute_change.is_none(),
            "on_mute_change should default to None"
        );
    }

    #[test]
    fn test_media_player_config_rejects_bad_trigger_shape() {
        let config = r#"
ubihome:
  name: "Test Media Player Bad Trigger"

sendspin: {}

media_player:
  - platform: sendspin
    name: "Living Room Speaker"
    on_play:
      - switch.turn_on: office_light
"#;

        let module = UbiHomePlatform::new(config, "config.yml");
        assert!(
            module.is_err(),
            "Sendspin module should reject on_play given as a bare sequence"
        );
    }

    #[test]
    fn test_media_player_config_rejects_out_of_range_volume() {
        let config = r#"
ubihome:
  name: "Test Media Player Bad Volume"

sendspin: {}

media_player:
  - platform: sendspin
    name: "Living Room Speaker"
    volume: 200
"#;

        let module = UbiHomePlatform::new(config, "config.yml");
        assert!(
            module.is_err(),
            "Sendspin module should reject a volume outside of 0-100"
        );
    }

    #[test]
    fn test_components_builds_media_player_entity() {
        let config = r#"
ubihome:
  name: "Test Media Player Components"

sendspin: {}

media_player:
  - platform: sendspin
    name: "Living Room Speaker"
    id: living_room_speaker
    on_play:
      then:
        - switch.turn_on: office_light
"#;

        let mut module = UbiHomePlatform::new(config, "config.yml").expect("should parse");
        let components = module.components();
        assert_eq!(components.len(), 1, "Should build exactly one component");
        match &components[0] {
            UbiComponent::MediaPlayer(media_player) => {
                assert_eq!(media_player.id, "living_room_speaker");
                assert_eq!(media_player.name, "Living Room Speaker");
                assert!(media_player.on_play.is_some());
                assert!(media_player.on_pause.is_none());
            }
            other => std::panic!("Expected a MediaPlayer component, got {:?}", other),
        }
    }

    #[test]
    fn test_components_builds_multiple_media_players() {
        let config = r#"
ubihome:
  name: "Test Multiple Media Players"

sendspin: {}

media_player:
  - platform: sendspin
    name: "Living Room Speaker"
    id: living_room_speaker
  - platform: sendspin
    name: "Kitchen Speaker"
    id: kitchen_speaker
"#;

        let mut module = UbiHomePlatform::new(config, "config.yml").expect("should parse");
        let components = module.components();
        assert_eq!(
            components.len(),
            2,
            "Should build both media_player entities"
        );
    }

    #[test]
    fn test_no_media_player_configured() {
        let config = r#"
ubihome:
  name: "Test No Media Player"

sendspin: {}
"#;

        let mut module = UbiHomePlatform::new(config, "config.yml").expect("should parse");
        assert_eq!(module.components().len(), 0);
    }

    #[test]
    fn test_media_player_config_rejects_unknown_field() {
        let config = r#"
ubihome:
  name: "Test Media Player Unknown Field"

sendspin: {}

media_player:
  - platform: sendspin
    name: "Living Room Speaker"
    bogus_field: 1
"#;

        let module = UbiHomePlatform::new(config, "config.yml");
        assert!(
            module.is_err(),
            "Sendspin module should reject an unknown media_player field"
        );
    }

    #[test]
    fn test_codecs_default_order() {
        use SendspinCodec::*;
        assert_eq!(resolve_codecs(None), vec![Flac, Opus, Pcm]);
        assert_eq!(resolve_codecs(Some(&[])), vec![Flac, Opus, Pcm]);
    }

    #[test]
    fn test_codecs_keep_order_dedup_and_append_pcm() {
        use SendspinCodec::*;
        assert_eq!(resolve_codecs(Some(&[Opus])), vec![Opus, Pcm]);
        assert_eq!(resolve_codecs(Some(&[Pcm, Opus])), vec![Pcm, Opus]);
        assert_eq!(
            resolve_codecs(Some(&[Opus, Flac, Opus])),
            vec![Opus, Flac, Pcm]
        );
    }

    #[test]
    fn test_supported_formats_order_and_opus_bit_depth() {
        let formats = supported_formats(
            &[SendspinCodec::Opus, SendspinCodec::Flac, SendspinCodec::Pcm],
            48000,
            24,
        );
        let summary: Vec<(&str, u8)> = formats
            .iter()
            .map(|f| (f.codec.as_str(), f.bit_depth))
            .collect();
        assert_eq!(summary, vec![("opus", 16), ("flac", 24), ("pcm", 24)]);
    }

    #[test]
    fn test_codecs_config_parsing() {
        let config = r#"
ubihome:
  name: "Test Codecs"

sendspin:
  codecs: [opus, pcm]
"#;
        let module = UbiHomePlatform::new(config, "config.yml").expect("valid config");
        assert_eq!(
            module.sendspin_config.codecs,
            Some(vec![SendspinCodec::Opus, SendspinCodec::Pcm])
        );

        let bad = "ubihome:\n  name: x\nsendspin:\n  codecs: [mp3]\n";
        assert!(UbiHomePlatform::new(bad, "config.yml").is_err());
    }
}

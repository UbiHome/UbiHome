use core::panic;
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::Device;
use log::{debug, error, info, trace, warn};
use sendspin::audio::decode::{Decoder, StreamDecoder};
use sendspin::audio::{
    AppliedControls, AudioBuffer, AudioFormat, CommitRejected, PlayerEvent, PlayerSession,
    SyncedPlayer, SyncedPlayerConfig,
};
use sendspin::protocol::messages::{AudioFormatSpec, PlayerState, PlayerV1Support};
use sendspin::sync::ClockSync;
use sendspin::ProtocolClientBuilder;
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::{future::Future, pin::Pin, str};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::Sender;
use tokio::time::Instant;
use ubihome_core::internal::sensors::{UbiComponent, UbiMediaPlayer};
use ubihome_core::state::StateStore;
use ubihome_core::template_media_player;
use ubihome_core::with_base_entity_properties;
use ubihome_core::NoConfig;
use ubihome_core::{config_template, ChangedMessage, Module, PublishedMessage};

/// Type alias for the clock sync reference
type ClockSyncRef = Arc<parking_lot::Mutex<ClockSync>>;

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
    /// Milliseconds of audio the server should send ahead before playback
    /// starts, and keep buffered during playback. Default: 1000.
    #[garde(range(max = 30_000))]
    pub start_buffer_ms: Option<u32>,
    /// How long to wait between attempts to open the audio output while it is
    /// unavailable (e.g. the audio server restarts). Default: 5s.
    #[serde(
        default,
        deserialize_with = "duration_str::deserialize_option_duration"
    )]
    #[garde(custom(validate_not_zero))]
    pub output_retry_interval: Option<Duration>,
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

fn validate_not_zero<C>(duration: &Option<Duration>, _context: &C) -> garde::Result {
    if *duration == Some(Duration::ZERO) {
        return Err(garde::Error::new("must be longer than 0s"));
    }
    Ok(())
}

/// Largest ongoing buffer the Sendspin protocol lets a player request.
const MAX_MIN_BUFFER_MS: u32 = 5_000;

const DEFAULT_OUTPUT_RETRY_INTERVAL: Duration = Duration::from_secs(5);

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
    start_buffer_ms: u32,
    output_retry_interval: Duration,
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

/// The opened audio device of a player, and what is needed to (re)open it.
struct Output<'a> {
    cfg: &'a PlayerRuntimeConfig,
    clock_sync: ClockSyncRef,
    player: Option<SyncedPlayer>,
    last_attempt: Option<Instant>,
}

impl Output<'_> {
    /// Opens the audio device and connects it to the session.
    ///
    /// The device is resolved on every call, so devices that appeared after
    /// startup (e.g. Bluetooth) are used.
    async fn open(&mut self, session: &mut PlayerSession, format: &AudioFormat) {
        // Release the previous device first, it may be exclusive.
        self.close(session).await;
        self.last_attempt = Some(Instant::now());

        let output_id = self.cfg.output_id.clone();
        let buffer_size = self.cfg.buffer_size;
        let format = format.clone();
        let clock_sync = Arc::clone(&self.clock_sync);
        let controls = session.controls().borrow().clone();
        // Talking to the audio server blocks.
        let result = tokio::task::spawn_blocking(move || {
            let device = resolve_output_device(output_id.as_deref());
            match &device {
                Some(d) => info!(
                    "Using device: {}",
                    d.id().map_or("Unknown Id".to_string(), |id| id.to_string())
                ),
                None => info!("No output device resolved; falling back to system default"),
            }
            let config = SyncedPlayerConfig {
                device,
                volume: controls.volume,
                muted: controls.muted,
                buffer_size,
            };
            SyncedPlayer::new(format, clock_sync, config).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let error = match result {
            Ok(player) => match session.install(player.control()) {
                Ok(()) => {
                    debug!("Synced audio output initialized");
                    self.player = Some(player);
                    return;
                }
                Err(e) => e.to_string(),
            },
            Err(e) => e,
        };
        error!(
            "Failed to open audio output, retrying in {:?}: {}",
            self.cfg.output_retry_interval, error
        );
    }

    /// Releases the audio device, so that an idle player does not block it.
    async fn close(&mut self, session: &mut PlayerSession) {
        if let Some(player) = self.player.take() {
            // Fails if the output is already lost, which is why it is closed.
            let _ = session.release_output();
            let _ = tokio::task::spawn_blocking(move || drop(player)).await;
            debug!("Audio output stopped, device released");
        }
    }

    /// When to try opening the device again: immediately if it worked for a
    /// while, otherwise once the retry interval has passed.
    fn next_attempt(&self) -> Instant {
        self.last_attempt
            .map_or_else(Instant::now, |at| at + self.cfg.output_retry_interval)
    }
}

/// Plays the streams of one server connection until it is closed.
async fn play(
    session: &mut PlayerSession,
    clock_sync: ClockSyncRef,
    cfg: &PlayerRuntimeConfig,
    changed_tx: &Sender<ChangedMessage>,
) {
    let mut output = Output {
        cfg,
        clock_sync,
        player: None,
        last_attempt: None,
    };
    // Set while a stream is active.
    let mut decoder: Option<StreamDecoder> = None;
    let mut reported_playing = false;
    let mut controls = session.controls();
    let mut reported_controls = controls.borrow_and_update().clone();

    loop {
        let retry_at = output.next_attempt();
        let retry_output = decoder.is_some() && output.player.is_none();

        tokio::select! {
            event = session.recv() => match event {
                Some(PlayerEvent::Start(config)) => {
                    debug!(
                        "Stream starting: codec='{}' {}Hz {}ch {}bit",
                        config.codec, config.sample_rate, config.channels, config.bit_depth
                    );
                    match StreamDecoder::new(&config) {
                        Ok(new_decoder) => {
                            // Keep the device open if the new stream fits it.
                            let reusable = output.player.as_ref().is_some_and(|player| {
                                player.format().sample_rate == config.sample_rate
                                    && player.format().channels == config.channels
                            });
                            if !reusable {
                                output.open(session, new_decoder.format()).await;
                            }
                            decoder = Some(new_decoder);
                        }
                        Err(e) => {
                            error!("Unsupported stream: {}", e);
                            decoder = None;
                            output.close(session).await;
                        }
                    }
                }
                Some(PlayerEvent::Audio(work)) => {
                    if let (Some(decoder), Some(_)) = (&decoder, &output.player) {
                        match decoder.decode(work.data()) {
                            Ok(samples) => {
                                let buffer = AudioBuffer {
                                    timestamp: work.timestamp(),
                                    samples,
                                    format: decoder.format().clone(),
                                };
                                match work.commit(buffer) {
                                    // Obsolete: superseded by a seek or stop.
                                    // Output: reported as `OutputLost` next.
                                    Ok(())
                                    | Err(CommitRejected::Obsolete | CommitRejected::Output(_)) => {}
                                    Err(e) => error!("Audio rejected: {}", e),
                                }
                            }
                            Err(e) => error!("Decode error: {}", e),
                        }
                    }
                }
                Some(PlayerEvent::Clear) => debug!("Stream cleared"),
                Some(PlayerEvent::End) => {
                    debug!("Stream ended");
                    decoder = None;
                    output.close(session).await;
                }
                Some(PlayerEvent::OutputLost(e)) => {
                    warn!("Audio output lost: {}", e);
                    output.close(session).await;
                }
                None => break,
            },
            _ = tokio::time::sleep_until(retry_at), if retry_output => {
                if let Some(decoder) = &decoder {
                    output.open(session, decoder.format()).await;
                }
            }
            Ok(()) = controls.changed() => {
                let AppliedControls { volume, muted, .. } = controls.borrow_and_update().clone();
                if volume != reported_controls.volume {
                    info!("Setting player volume to {}", volume);
                    report(cfg, changed_tx, None, Some(volume), None);
                }
                if muted != reported_controls.muted {
                    info!("Setting player mute to {}", muted);
                    report(cfg, changed_tx, None, None, Some(muted));
                }
                reported_controls.volume = volume;
                reported_controls.muted = muted;
            }
        }

        // Only report playback that can actually be heard.
        let playing = decoder.is_some() && output.player.is_some();
        if playing != reported_playing {
            reported_playing = playing;
            report(cfg, changed_tx, Some(playing), None, None);
        }
    }
    output.close(session).await;
}

/// Reports a state change of the media player to the rest of UbiHome.
fn report(
    cfg: &PlayerRuntimeConfig,
    changed_tx: &Sender<ChangedMessage>,
    playing: Option<bool>,
    volume: Option<u8>,
    muted: Option<bool>,
) {
    let _ = changed_tx.send(ChangedMessage::MediaPlayerStateChange {
        key: cfg.media_player_id.clone(),
        playing,
        volume: volume.map(f32::from),
        muted,
    });
}

/// Runs a single Sendspin player: connects to `cfg.server`, decodes audio and
/// plays it back, reconnecting with backoff until the module is torn down.
/// Never returns under normal operation; one of these runs per `media_player`
/// entry, all sharing the same `server`/`bit_depth`/`sample_rate`/`buffer_size`.
async fn run_player(cfg: PlayerRuntimeConfig, changed_tx: Sender<ChangedMessage>) {
    // Enumerate devices once at startup so users can discover output ids from
    // the `Devices:` log lines. Only when debug logging is enabled, since the
    // authoritative selection happens per playback.
    if log::log_enabled!(log::Level::Debug) {
        let output_id = cfg.output_id.clone();
        let _ = tokio::task::spawn_blocking(move || {
            resolve_output_device(output_id.as_deref());
        })
        .await;
    }

    info!(
        "Player config: codecs=[{}], start_buffer={}ms",
        cfg.codecs
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        cfg.start_buffer_ms
    );

    // Reconnect loop: a Sendspin connection can drop silently (server
    // restart, network blip, idle timeout). Reconnect with exponential
    // backoff instead of exiting the module, which would drop this player
    // until UbiHome is restarted.
    let initial_backoff = Duration::from_secs(1);
    let max_backoff = Duration::from_secs(600);
    // A connection must stay up at least this long to be treated as stable.
    // Connections that drop sooner keep escalating the backoff, so a server
    // that accepts the connection and then drops the session immediately is
    // not reconnected roughly once per second.
    let stable_connection = Duration::from_secs(10);
    let mut backoff = initial_backoff;
    // Volume and mute set by the server survive a reconnect.
    let mut volume = cfg.volume;
    let mut muted = cfg.muted;

    loop {
        info!("Connecting to Sendspin server at {}...", cfg.server);
        let builder = ProtocolClientBuilder::builder()
            .client_id(cfg.id.clone())
            .name(cfg.name.clone())
            .player_v1_support(PlayerV1Support {
                supported_formats: supported_formats(&cfg.codecs, cfg.sample_rate, cfg.bit_depth),
                buffer_capacity: 50 * 1024 * 1024, // 50 MB
                supported_commands: vec!["volume".to_string(), "mute".to_string()],
            })
            // Playback is scheduled by the server, so it has to do the buffering.
            .initial_player_state(PlayerState {
                volume: Some(volume),
                muted: Some(muted),
                static_delay_ms: Some(0),
                supported_commands: None,
                min_buffer_ms: Some(cfg.start_buffer_ms.min(MAX_MIN_BUFFER_MS)),
                required_lead_time_ms: Some(cfg.start_buffer_ms),
            })
            .build();

        let client = match builder.connect(&cfg.server).await {
            Ok(client) => client,
            Err(e) => {
                error!(
                    "Failed to connect to Sendspin server at {}: {}. Retrying in {:?}",
                    cfg.server, e, backoff
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(max_backoff);
                continue;
            }
        };
        info!("Connected to Sendspin server at {}", cfg.server);
        let connected_at = Instant::now();

        let conn = client.split();
        // Unused receivers would buffer everything the server sends.
        drop(conn.messages);
        drop(conn.artwork);
        drop(conn.visualizer);
        let _guard = conn.guard;
        let mut session: PlayerSession = conn.player.attach_empty();

        play(&mut session, conn.clock_sync, &cfg, &changed_tx).await;

        let controls = session.controls().borrow().clone();
        volume = controls.volume;
        muted = controls.muted;
        session.shutdown().await;

        // Reset the backoff only if the connection stayed up long enough to
        // be considered stable, so a brief blip reconnects quickly while a
        // connection that drops immediately keeps backing off.
        if connected_at.elapsed() >= stable_connection {
            backoff = initial_backoff;
        }
        warn!(
            "Sendspin connection to {} closed; reconnecting in {:?}",
            cfg.server, backoff
        );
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
        let start_buffer_ms = self.sendspin_config.start_buffer_ms.unwrap_or(1000);
        let output_retry_interval = self
            .sendspin_config
            .output_retry_interval
            .unwrap_or(DEFAULT_OUTPUT_RETRY_INTERVAL);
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
                    output_retry_interval,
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
    fn test_start_buffer_range() {
        let parse = |value: &str| {
            let config = format!("ubihome:\n  name: Test\nsendspin:\n  start_buffer_ms: {value}\n");
            UbiHomePlatform::new(&config, "config.yml")
                .map(|module| module.sendspin_config.start_buffer_ms)
        };
        assert_eq!(parse("3000"), Ok(Some(3000)));
        assert!(parse("30001").is_err());
    }

    #[test]
    fn test_output_retry_interval_parsing() {
        let parse = |options: &str| {
            let config = format!("ubihome:\n  name: Test\nsendspin:\n{options}");
            UbiHomePlatform::new(&config, "config.yml")
                .map(|module| module.sendspin_config.output_retry_interval)
        };
        assert_eq!(
            parse("  output_retry_interval: 30s\n"),
            Ok(Some(Duration::from_secs(30)))
        );
        assert_eq!(parse("  bit_depth: 16\n"), Ok(None));
        assert!(parse("  output_retry_interval: soon\n").is_err());
        assert!(parse("  output_retry_interval: 0s\n").is_err());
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

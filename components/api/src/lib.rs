use esphome_native_api::esphomeapi::EspHomeApi;
use esphome_native_api::hash::hash_fnv1;
use esphome_native_api::parser::ProtoMessage;
use esphome_native_api::proto::BinarySensorStateResponse;
use esphome_native_api::proto::BluetoothLeAdvertisementResponse;
use esphome_native_api::proto::BluetoothProxyCapabilities;
use esphome_native_api::proto::BluetoothServiceData;
use esphome_native_api::proto::DeviceCapabilitiesResponse;
use esphome_native_api::proto::EntityCategory;
use esphome_native_api::proto::LightStateResponse;
use esphome_native_api::proto::ListEntitiesBinarySensorResponse;
use esphome_native_api::proto::ListEntitiesButtonResponse;
use esphome_native_api::proto::ListEntitiesDoneResponse;
use esphome_native_api::proto::ListEntitiesLightResponse;
use esphome_native_api::proto::ListEntitiesNumberResponse;
use esphome_native_api::proto::ListEntitiesSensorResponse;
use esphome_native_api::proto::ListEntitiesSwitchResponse;
use esphome_native_api::proto::ListEntitiesTextSensorResponse;
use esphome_native_api::proto::NumberStateResponse;
use esphome_native_api::proto::SensorLastResetType;
use esphome_native_api::proto::SensorStateClass;
use esphome_native_api::proto::SensorStateResponse;
use esphome_native_api::proto::SubscribeLogsResponse;
use esphome_native_api::proto::SwitchStateResponse;
use esphome_native_api::proto::TextSensorStateResponse;
use esphome_native_api::Error;
use esphome_native_api::HandshakeError;
use log::debug;
use log::error;
use log::info;
use log::warn;
use serde::{Deserialize, Deserializer};
use ubihome_core::configuration::base::EntityCategory as UbiEntityCategory;

fn entity_category_from(category: Option<UbiEntityCategory>) -> i32 {
    match category {
        Some(UbiEntityCategory::Diagnostic) => EntityCategory::Diagnostic as i32,
        Some(UbiEntityCategory::Config) => EntityCategory::Config as i32,
        None => EntityCategory::None as i32,
    }
}
use std::collections::HashMap;
use std::net::SocketAddr;
use std::num::ParseIntError;
use std::{future::Future, pin::Pin, str};
use tokio::net::TcpSocket;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::Sender;
use ubihome_core::features::ip::get_ip_address;
use ubihome_core::features::ip::get_network_mac_address;
use ubihome_core::NoConfig;
use ubihome_core::{
    config_template,
    internal::sensors::UbiComponent,
    state::{EntityState, StateStore},
    ChangedMessage, Module, PublishedMessage,
};

use ubihome_core::constants::is_readable_string_option;

/// Log an API connection error at a level that reflects who can act on it.
///
/// - `debug`: routine lifecycle events — the peer disconnected or never
///   completed a handshake (e.g. a port probe). Not a problem.
/// - `warn`: the specific peer- or transport-caused problems we recognize and
///   the application cannot prevent (wrong encryption key, protocol mismatch,
///   malformed/undecodable frames). Worth noting, but not our fault.
/// - `error`: everything else. Default to error so any unexpected fault is
///   visible; downgrade to `warn` only for cases we have explicitly classified.
fn log_api_error(context: &str, err: &Error) {
    match err {
        Error::Disconnected(_)
        | Error::Handshake(HandshakeError::NoData | HandshakeError::Aborted) => {
            debug!("{context}: {err}");
        }
        Error::Frame(_)
        | Error::Handshake(
            HandshakeError::InvalidMarker(_)
            | HandshakeError::EncryptionProtocolMismatch(_)
            | HandshakeError::MalformedFrame
            | HandshakeError::MacFailure,
        ) => {
            warn!("{context}: {err}");
        }
        _ => {
            error!("{context}: {err}");
        }
    }
}

#[derive(Clone, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct ApiEncryptionConfig {
    #[garde(ascii, length(min = 44, max = 44))]
    pub key: Option<String>,
}

// The encryption key is a pre-shared credential and must never be written to
// logs, including at debug/trace level. A manual `Debug` impl redacts the key
// so that any accidental `{:?}` formatting (now or in the future) cannot leak
// it, while still showing whether a key is configured.
impl std::fmt::Debug for ApiEncryptionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiEncryptionConfig")
            .field("key", &self.key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Clone, Deserialize, Debug, Validate)]
#[serde(deny_unknown_fields)]
pub struct ApiConfig {
    #[serde(default = "default_port")]
    #[garde(range(min = 1, max = 65535))]
    pub port: u16,
    #[garde(dive)]
    pub encryption: Option<ApiEncryptionConfig>,
    #[garde(custom(is_readable_string_option), length(min = 3, max = 64))]
    pub suggested_area: Option<String>,
}

fn mac_to_u64(mac: &str) -> Result<u64, ParseIntError> {
    let mac = mac.replace(":", "");
    u64::from_str_radix(&mac, 16)
}

const fn default_port() -> u16 {
    6053
}

config_template!(
    api, ApiConfig, NoConfig, NoConfig, NoConfig, NoConfig, NoConfig, NoConfig, NoConfig, NoConfig
);

#[derive(Clone, Debug)]
pub struct UbiHomePlatform {
    config: CoreConfig,
}

impl Module for UbiHomePlatform {
    fn new(config_string: &str, config_path: &str) -> Result<Self, String> {
        let config =
            ubihome_core::validation::validate_config::<CoreConfig>(config_string, config_path)?;

        Ok(UbiHomePlatform { config })
    }

    fn components(&mut self) -> Vec<UbiComponent> {
        Vec::new()
    }

    fn run(
        &self,
        sender: Sender<ChangedMessage>,
        receiver: Receiver<PublishedMessage>,
        state: StateStore,
    ) -> Pin<Box<dyn Future<Output = Result<(), Box<dyn std::error::Error>>> + Send + 'static>>
    {
        let ip = get_ip_address().unwrap();
        let mac = get_network_mac_address(ip).unwrap();

        let server_base = match EspHomeApi::builder()
            .api_version_major(1)
            .api_version_minor(42)
            .encryption_key_opt(
                self.config
                    .api
                    .encryption
                    .as_ref()
                    .and_then(|e| e.key.clone()),
            )
            .server_info("UbiHome".to_string())
            .name(self.config.ubihome.name.clone())
            .friendly_name(
                self.config
                    .ubihome
                    .friendly_name
                    .clone()
                    .unwrap_or(self.config.ubihome.name.clone()),
            )
            // .bluetooth_mac_address("18:65:71:EB:5A:FB".to_string())
            .mac(mac)
            .manufacturer(whoami::distro().to_string() + " " + &whoami::arch().to_string())
            .model(whoami::devicename())
            .legacy_voice_assistant_version(0)
            .voice_assistant_feature_flags(0)
            .legacy_bluetooth_proxy_version(1)
            .bluetooth_proxy_feature_flags(1)
            // project_name: "".to_owned(),
            // compilation_time: "".to_owned(),
            // project_version: "".to_owned(),
            .suggested_area(
                self.config
                    .api
                    .suggested_area
                    .clone()
                    .unwrap_or("".to_string()),
            )
            .build()
        {
            Ok(server) => server,
            Err(err) => {
                return Box::pin(async move { Err(Box::new(err) as Box<dyn std::error::Error>) });
            }
        };

        let config = self.config.clone();
        // let mut api_components = self.components.();
        let mut api_components_by_key: HashMap<u32, ProtoMessage> = HashMap::new();
        let mut api_components_key_id: HashMap<String, u32> = HashMap::new();
        info!("Starting API with config: {:?}", config.api);

        Box::pin(async move {
            {
                let components = state.components().to_vec();
                for component in components {
                    // Internal components (configured with an id but no name) are
                    // not exposed over the API.
                    if component.is_internal() {
                        continue;
                    }
                    match component {
                        UbiComponent::Switch(switch_entity) => {
                            let key = hash_fnv1(&switch_entity.id);
                            let component_switch_entity = ProtoMessage::ListEntitiesSwitchResponse(
                                ListEntitiesSwitchResponse {
                                    object_id: switch_entity.id.clone(),
                                    key,
                                    name: switch_entity.name,
                                    device_id: 0,
                                    icon: switch_entity.icon.unwrap_or_default(),
                                    device_class: switch_entity.device_class.unwrap_or_default(),
                                    disabled_by_default: false,
                                    entity_category: entity_category_from(
                                        switch_entity.entity_category,
                                    ),
                                    assumed_state: switch_entity.assumed_state,
                                },
                            );
                            api_components_by_key.insert(key, component_switch_entity);
                            api_components_key_id.insert(switch_entity.id.clone(), key);
                        }
                        UbiComponent::Button(button) => {
                            let key = hash_fnv1(&button.id);
                            let component_button = ProtoMessage::ListEntitiesButtonResponse(
                                ListEntitiesButtonResponse {
                                    object_id: button.id.clone(),
                                    key,
                                    name: button.name,
                                    device_id: 0,
                                    icon: button.icon.unwrap_or_default(),
                                    device_class: "".to_string(),
                                    disabled_by_default: false,
                                    entity_category: entity_category_from(button.entity_category),
                                },
                            );
                            api_components_by_key.insert(key, component_button);
                            api_components_key_id.insert(button.id.clone(), key);
                        }
                        UbiComponent::Sensor(sensor) => {
                            let key = hash_fnv1(&sensor.id);
                            #[allow(deprecated)]
                            let component_sensor = ProtoMessage::ListEntitiesSensorResponse(
                                ListEntitiesSensorResponse {
                                    object_id: sensor.id.clone(),
                                    key,
                                    name: sensor.name,
                                    device_id: 0,
                                    icon: "".to_string(),
                                    unit_of_measurement: sensor
                                        .unit_of_measurement
                                        .unwrap_or("".to_string()),
                                    accuracy_decimals: sensor.accuracy_decimals.unwrap_or(2),
                                    force_update: false,
                                    device_class: sensor.device_class.unwrap_or("".to_string()),
                                    state_class: SensorStateClass::StateClassMeasurement as i32,
                                    legacy_last_reset_type: SensorLastResetType::LastResetNone
                                        as i32,
                                    disabled_by_default: false,
                                    entity_category: entity_category_from(sensor.entity_category),
                                },
                            );
                            api_components_by_key.insert(key, component_sensor);
                            api_components_key_id.insert(sensor.id.clone(), key);
                        }
                        UbiComponent::BinarySensor(binary_sensor) => {
                            let key = hash_fnv1(&binary_sensor.id);
                            let component_binary_sensor =
                                ProtoMessage::ListEntitiesBinarySensorResponse(
                                    ListEntitiesBinarySensorResponse {
                                        object_id: binary_sensor.id.clone(),
                                        key,
                                        name: binary_sensor.name,
                                        device_id: 0,
                                        icon: "".to_string(),
                                        device_class: binary_sensor
                                            .device_class
                                            .unwrap_or("".to_string()),
                                        is_status_binary_sensor: false,
                                        disabled_by_default: false,
                                        entity_category: entity_category_from(
                                            binary_sensor.entity_category,
                                        ),
                                    },
                                );
                            api_components_by_key.insert(key, component_binary_sensor);
                            api_components_key_id.insert(binary_sensor.id.clone(), key);
                        }
                        UbiComponent::Light(light) => {
                            let key = hash_fnv1(&light.id);
                            #[allow(deprecated)]
                            let component_light = ProtoMessage::ListEntitiesLightResponse(
                                ListEntitiesLightResponse {
                                    object_id: light.id.clone(),
                                    key,
                                    name: light.name,
                                    device_id: 0,
                                    icon: light.icon.unwrap_or_default(),
                                    disabled_by_default: false,
                                    entity_category: entity_category_from(light.entity_category),
                                    supported_color_modes: vec![],
                                    min_mireds: 153.0,
                                    max_mireds: 500.0,
                                    effects: vec![],
                                    legacy_supports_brightness: false,
                                    legacy_supports_rgb: false,
                                    legacy_supports_white_value: false,
                                    legacy_supports_color_temperature: false,
                                },
                            );
                            api_components_by_key.insert(key, component_light);
                            api_components_key_id.insert(light.id.clone(), key);
                        }
                        UbiComponent::Number(number) => {
                            let key = hash_fnv1(&number.id);
                            let component_number = ProtoMessage::ListEntitiesNumberResponse(
                                ListEntitiesNumberResponse {
                                    object_id: number.id.clone(),
                                    key,
                                    name: number.name,
                                    device_id: 0,
                                    icon: number.icon.unwrap_or_default(),
                                    min_value: number.min_value,
                                    max_value: number.max_value,
                                    step: number.step,
                                    disabled_by_default: false,
                                    entity_category: entity_category_from(number.entity_category),
                                    unit_of_measurement: number
                                        .unit_of_measurement
                                        .unwrap_or_default(),
                                    mode: number.mode,
                                    device_class: number.device_class.unwrap_or_default(),
                                },
                            );
                            api_components_by_key.insert(key, component_number);
                            api_components_key_id.insert(number.id.clone(), key);
                        }
                        UbiComponent::TextSensor(text_sensor) => {
                            let key = hash_fnv1(&text_sensor.id);
                            let component_text_sensor =
                                ProtoMessage::ListEntitiesTextSensorResponse(
                                    ListEntitiesTextSensorResponse {
                                        object_id: text_sensor.id.clone(),
                                        key,
                                        name: text_sensor.name,
                                        device_id: 0,
                                        icon: text_sensor.icon.unwrap_or_default(),
                                        disabled_by_default: false,
                                        entity_category: entity_category_from(
                                            text_sensor.entity_category,
                                        ),
                                        device_class: text_sensor.device_class.unwrap_or_default(),
                                    },
                                );
                            api_components_by_key.insert(key, component_text_sensor);
                            api_components_key_id.insert(text_sensor.id.clone(), key);
                        }
                        UbiComponent::MediaPlayer(_media_player) => {
                            // The vendored ESPHome API protocol has no
                            // media_player message support yet; skip exposing
                            // it over the native API for now.
                        }
                    }
                }
            }

            let addr: SocketAddr = format!("0.0.0.0:{}", config.api.port).parse().unwrap();
            let socket = TcpSocket::new_v4().unwrap();
            socket.set_reuseaddr(true).unwrap();

            socket.bind(addr).unwrap();

            let listener = socket.listen(128).unwrap();

            // let listener = TcpListener::bind(&addr).await?;
            debug!("Listening on: {}", addr);

            loop {
                // Asynchronously wait for an inbound socket.
                let (socket, _) = listener.accept().await?;
                let server = server_base.clone();
                let mut receiver_clone = receiver.resubscribe();
                let api_components_key_id_clone = api_components_key_id.clone();
                let api_components_key_id_clone_for_subscribe = api_components_key_id.clone();
                let api_components_clone = api_components_by_key.clone();
                let cloned_sender = sender.clone();
                let state_clone = state.clone();
                tokio::spawn({
                    async move {
                        debug!("Accepted request from {}", socket.peer_addr().unwrap());
                        let connection = match server.start(socket).await {
                            Ok(connection) => connection,
                            Err(err) => {
                                log_api_error("Failed to start API connection", &err);
                                return;
                            }
                        };

                        let tx = connection.sender();
                        let mut rx = connection.receiver();
                        let tx_clone = tx.clone();

                        // Send Messages
                        tokio::spawn(async move {
                            loop {
                                let cmd = match receiver_clone.recv().await {
                                    Ok(cmd) => cmd,
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                        warn!(
                                            "API state-forwarding receiver lagged behind by {} messages; some state updates may have been missed",
                                            n
                                        );
                                        continue;
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                };
                                let message = match cmd {
                                    PublishedMessage::SensorValueChanged { key, value } => {
                                        api_components_key_id_clone.get(&key).map(|key| {
                                            debug!("SensorValueChanged: {:?}", value);
                                            ProtoMessage::SensorStateResponse(SensorStateResponse {
                                                key: *key,
                                                device_id: 0,
                                                state: value,
                                                missing_state: false,
                                            })
                                        })
                                    }
                                    PublishedMessage::BinarySensorValueChanged { key, value } => {
                                        api_components_key_id_clone.get(&key).map(|key| {
                                            debug!("BinarySensorValueChanged: {:?}", value);
                                            ProtoMessage::BinarySensorStateResponse(
                                                BinarySensorStateResponse {
                                                    key: *key,
                                                    device_id: 0,
                                                    state: value,
                                                    missing_state: false,
                                                },
                                            )
                                        })
                                    }
                                    PublishedMessage::SwitchStateChange { key, state } => {
                                        api_components_key_id_clone.get(&key).map(|key| {
                                            debug!("SwitchStateChanged: {:?}", state);
                                            ProtoMessage::SwitchStateResponse(SwitchStateResponse {
                                                key: *key,
                                                device_id: 0,
                                                state,
                                                missing_state: false,
                                            })
                                        })
                                    }
                                    PublishedMessage::LightStateChange {
                                        key,
                                        state,
                                        brightness,
                                        red,
                                        green,
                                        blue,
                                    } => {
                                        api_components_key_id_clone.get(&key).map(|key| {
                                            debug!("LightStateChanged: state={:?}, brightness={:?}, rgb=({:?},{:?},{:?})", state, brightness, red, green, blue);
                                            ProtoMessage::LightStateResponse(LightStateResponse {
                                                key: *key,
                                                device_id: 0,
                                                state,
                                                brightness: brightness.unwrap_or(0.0),
                                                color_mode: 1, // RGB mode, could be made configurable
                                                color_brightness: brightness.unwrap_or(0.0),
                                                red: red.unwrap_or(0.0),
                                                green: green.unwrap_or(0.0),
                                                blue: blue.unwrap_or(0.0),
                                                white: 0.0, // Not currently supported
                                                color_temperature: 0.0, // Not currently supported
                                                cold_white: 0.0, // Not currently supported
                                                warm_white: 0.0, // Not currently supported
                                                effect: "".to_string(), // No effect currently
                                            })
                                        })
                                    }
                                    PublishedMessage::NumberValueChanged { key, value } => {
                                        api_components_key_id_clone.get(&key).map(|key| {
                                            debug!("NumberValueChanged: {:?}", value);
                                            ProtoMessage::NumberStateResponse(NumberStateResponse {
                                                key: *key,
                                                device_id: 0,
                                                state: value,
                                                missing_state: false,
                                            })
                                        })
                                    }
                                    PublishedMessage::TextSensorValueChanged { key, value } => {
                                        api_components_key_id_clone.get(&key).map(|key| {
                                            debug!("TextSensorValueChanged: {:?}", value);
                                            ProtoMessage::TextSensorStateResponse(
                                                TextSensorStateResponse {
                                                    key: *key,
                                                    device_id: 0,
                                                    state: value,
                                                    missing_state: false,
                                                },
                                            )
                                        })
                                    }
                                    PublishedMessage::BluetoothProxyMessage(msg) => {
                                        debug!("BluetoothProxyMessage: {:?}", msg);
                                        #[allow(deprecated)]
                                        let service_data: Vec<BluetoothServiceData> = msg
                                            .service_data
                                            .iter()
                                            .map(|(k, v)| BluetoothServiceData {
                                                uuid: k.to_string(),
                                                data: v.clone(),
                                                legacy_data: Vec::new(),
                                            })
                                            .collect();
                                        #[allow(deprecated)]
                                        let manufacturer_data = msg
                                            .manufacturer_data
                                            .iter()
                                            .map(|(k, v)| BluetoothServiceData {
                                                uuid: k.to_string(),
                                                data: v.clone(),
                                                legacy_data: Vec::new(),
                                            })
                                            .collect();
                                        let test = BluetoothLeAdvertisementResponse {
                                            address: mac_to_u64(&msg.mac).unwrap(),
                                            rssi: msg.rssi.into(),
                                            address_type: 1,
                                            name: msg.name.as_bytes().to_vec(),
                                            service_uuids: msg.service_uuids,
                                            service_data,
                                            manufacturer_data,
                                        };
                                        Some(ProtoMessage::BluetoothLeAdvertisementResponse(test))
                                    }
                                    _ => None,
                                };

                                if let Some(message) = message {
                                    // A send error means the client disconnected; stop
                                    // forwarding state updates for this connection.
                                    if tx_clone.send(message).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        });

                        // Read Loop
                        tokio::spawn(async move {
                            while let Ok(message) = rx.recv().await {
                                // Process the received message
                                debug!("Received message: {:?}", message);

                                match message {
                                    ProtoMessage::ListEntitiesRequest(list_entities_request) => {
                                        debug!("ListEntitiesRequest: {:?}", list_entities_request);

                                        for sensor in api_components_clone.values() {
                                            tx.send(sensor.clone()).await.unwrap();
                                        }
                                        tx.send(ProtoMessage::ListEntitiesDoneResponse(
                                            ListEntitiesDoneResponse {},
                                        ))
                                        .await
                                        .unwrap();
                                    }
                                    ProtoMessage::DeviceCapabilitiesRequest(request) => {
                                        debug!("DeviceCapabilitiesRequest: {:?}", request);
                                        // Clients wait for this response before subscribing
                                        // to states, so it must always be answered.
                                        // Mirrors the feature flags sent in DeviceInfoResponse.
                                        let response_message = DeviceCapabilitiesResponse {
                                            bluetooth_proxy: Some(BluetoothProxyCapabilities {
                                                feature_flags: 1,
                                                mac_address: String::new(),
                                            }),
                                            ..Default::default()
                                        };
                                        if tx
                                            .send(ProtoMessage::DeviceCapabilitiesResponse(
                                                response_message,
                                            ))
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    ProtoMessage::SubscribeLogsRequest(request) => {
                                        debug!("SubscribeLogsRequest: {:?}", request);
                                        let response_message = SubscribeLogsResponse {
                                            level: 0,
                                            message: "Test log".to_string().into_bytes(),
                                        };
                                        tx.send(ProtoMessage::SubscribeLogsResponse(
                                            response_message,
                                        ))
                                        .await
                                        .unwrap();
                                    }
                                    ProtoMessage::SubscribeBluetoothLeAdvertisementsRequest(
                                        request,
                                    ) => {
                                        debug!(
                                            "SubscribeBluetoothLeAdvertisementsRequest: {:?}",
                                            request
                                        );
                                        // let response_message = proto::BluetoothLeAdvertisementResponse {
                                        //     address: u64::from_str_radix("000000000000", 16).unwrap(),
                                        //     rssi: -100,
                                        //     address_type: 0,
                                        //     // data: vec![0, 1, 2, 3, 4, 5],
                                        // };
                                        // answer_buf = [
                                        //     answer_buf,
                                        //     to_packet(ProtoMessage::BluetoothLeAdvertisementResponse(
                                        //         response_message,
                                        //     ))
                                        //     .unwrap(),
                                        // ]
                                        // .concat();
                                    }
                                    ProtoMessage::UnsubscribeBluetoothLeAdvertisementsRequest(
                                        request,
                                    ) => {
                                        debug!(
                                            "UnsubscribeBluetoothLeAdvertisementsRequest: {:?}",
                                            request
                                        );
                                        // let response_message = proto::BluetoothLeAdvertisementResponse {
                                        //     address: u64::from_str_radix("000000000000", 16).unwrap(),
                                        //     rssi: -100,
                                        //     address_type: 0,
                                        //     // data: vec![0, 1, 2, 3, 4, 5],
                                        // };
                                        // answer_buf = [
                                        //     answer_buf,
                                        //     to_packet(ProtoMessage::BluetoothLeAdvertisementResponse(
                                        //         response_message,
                                        //     ))
                                        //     .unwrap(),
                                        // ]
                                        // .concat();
                                    }
                                    ProtoMessage::SubscribeStatesRequest(
                                        subscribe_states_request,
                                    ) => {
                                        debug!(
                                            "SubscribeStatesRequest: {:?}",
                                            subscribe_states_request
                                        );
                                        for (entity_key, entity_state) in state_clone.get_all() {
                                            let Some(key) =
                                                api_components_key_id_clone_for_subscribe
                                                    .get(&entity_key)
                                            else {
                                                continue;
                                            };
                                            let message = match entity_state {
                                                EntityState::Switch(state) => {
                                                    ProtoMessage::SwitchStateResponse(
                                                        SwitchStateResponse {
                                                            key: *key,
                                                            device_id: 0,
                                                            state,
                                                            missing_state: false,
                                                        },
                                                    )
                                                }
                                                EntityState::BinarySensor(state) => {
                                                    ProtoMessage::BinarySensorStateResponse(
                                                        BinarySensorStateResponse {
                                                            key: *key,
                                                            device_id: 0,
                                                            state,
                                                            missing_state: false,
                                                        },
                                                    )
                                                }
                                                EntityState::Sensor(state) => {
                                                    ProtoMessage::SensorStateResponse(
                                                        SensorStateResponse {
                                                            key: *key,
                                                            device_id: 0,
                                                            state,
                                                            missing_state: false,
                                                        },
                                                    )
                                                }
                                                EntityState::Number(state) => {
                                                    ProtoMessage::NumberStateResponse(
                                                        NumberStateResponse {
                                                            key: *key,
                                                            device_id: 0,
                                                            state,
                                                            missing_state: false,
                                                        },
                                                    )
                                                }
                                                EntityState::TextSensor(state) => {
                                                    ProtoMessage::TextSensorStateResponse(
                                                        TextSensorStateResponse {
                                                            key: *key,
                                                            device_id: 0,
                                                            state,
                                                            missing_state: false,
                                                        },
                                                    )
                                                }
                                                EntityState::Light {
                                                    state,
                                                    brightness,
                                                    red,
                                                    green,
                                                    blue,
                                                } => ProtoMessage::LightStateResponse(
                                                    LightStateResponse {
                                                        key: *key,
                                                        device_id: 0,
                                                        state,
                                                        brightness: brightness.unwrap_or(0.0),
                                                        color_mode: 1,
                                                        color_brightness: brightness.unwrap_or(0.0),
                                                        red: red.unwrap_or(0.0),
                                                        green: green.unwrap_or(0.0),
                                                        blue: blue.unwrap_or(0.0),
                                                        white: 0.0,
                                                        color_temperature: 0.0,
                                                        cold_white: 0.0,
                                                        warm_white: 0.0,
                                                        effect: "".to_string(),
                                                    },
                                                ),
                                            };
                                            if tx.send(message).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    ProtoMessage::SubscribeHomeassistantServicesRequest(
                                        request,
                                    ) => {
                                        debug!(
                                            "SubscribeHomeassistantServicesRequest: {:?}",
                                            request
                                        );
                                    }
                                    ProtoMessage::SubscribeHomeAssistantStatesRequest(
                                        subscribe_homeassistant_services_request,
                                    ) => {
                                        debug!(
                                            "SubscribeHomeAssistantStatesRequest: {:?}",
                                            subscribe_homeassistant_services_request
                                        );
                                        // let response_message =
                                        //     SubscribeHomeAssistantStateResponse {
                                        //         entity_id: "test".to_string(),
                                        //         attribute: "test".to_string(),
                                        //         once: true,
                                        //     };
                                    }
                                    ProtoMessage::ButtonCommandRequest(button_command_request) => {
                                        debug!(
                                            "ButtonCommandRequest: {:?}",
                                            button_command_request
                                        );
                                        let button = api_components_clone
                                            .get(&button_command_request.key)
                                            .unwrap();
                                        if let ProtoMessage::ListEntitiesButtonResponse(button) =
                                            button
                                        {
                                            debug!("ButtonCommandRequest: {:?}", button);
                                            let msg = ChangedMessage::ButtonPress {
                                                key: button.object_id.clone(),
                                            };

                                            cloned_sender.send(msg).unwrap();
                                        }
                                    }
                                    ProtoMessage::SwitchCommandRequest(switch_command_request) => {
                                        debug!(
                                            "SwitchCommandRequest: {:?}",
                                            switch_command_request
                                        );
                                        let switch_entity = api_components_clone
                                            .get(&switch_command_request.key)
                                            .unwrap();
                                        if let ProtoMessage::ListEntitiesSwitchResponse(
                                            switch_entity,
                                        ) = switch_entity
                                        {
                                            debug!(
                                                "switch_entityCommandRequest: {:?}",
                                                switch_entity
                                            );
                                            let msg = ChangedMessage::SwitchStateCommand {
                                                key: switch_entity.object_id.clone(),
                                                state: switch_command_request.state,
                                            };

                                            cloned_sender.send(msg).unwrap();
                                        }
                                    }
                                    ProtoMessage::LightCommandRequest(light_command_request) => {
                                        debug!("LightCommandRequest: {:?}", light_command_request);
                                        let light_entity = api_components_clone
                                            .get(&light_command_request.key)
                                            .unwrap();
                                        if let ProtoMessage::ListEntitiesLightResponse(
                                            light_entity,
                                        ) = light_entity
                                        {
                                            debug!("LightCommandRequest: {:?}", light_entity);
                                            let msg = ChangedMessage::LightStateCommand {
                                                key: light_entity.object_id.clone(),
                                                state: light_command_request.state,
                                                brightness: if light_command_request.has_brightness
                                                {
                                                    Some(light_command_request.brightness)
                                                } else {
                                                    None
                                                },
                                                red: if light_command_request.has_rgb {
                                                    Some(light_command_request.red)
                                                } else {
                                                    None
                                                },
                                                green: if light_command_request.has_rgb {
                                                    Some(light_command_request.green)
                                                } else {
                                                    None
                                                },
                                                blue: if light_command_request.has_rgb {
                                                    Some(light_command_request.blue)
                                                } else {
                                                    None
                                                },
                                            };

                                            cloned_sender.send(msg).unwrap();
                                        }
                                    }
                                    ProtoMessage::NumberCommandRequest(number_command_request) => {
                                        debug!(
                                            "NumberCommandRequest: {:?}",
                                            number_command_request
                                        );
                                        let number_entity = api_components_clone
                                            .get(&number_command_request.key)
                                            .unwrap();
                                        if let ProtoMessage::ListEntitiesNumberResponse(
                                            number_entity,
                                        ) = number_entity
                                        {
                                            debug!("NumberCommandRequest: {:?}", number_entity);
                                            let msg = ChangedMessage::NumberValueCommand {
                                                key: number_entity.object_id.clone(),
                                                value: number_command_request.state,
                                            };

                                            cloned_sender.send(msg).unwrap();
                                        }
                                    }
                                    _ => {
                                        debug!("Ignore message type: {:?}", message);
                                    }
                                }
                            }
                        });

                        // A peer going away is the normal way a session ends;
                        // anything else is classified by log_api_error.
                        match connection.wait().await {
                            Ok(()) => debug!("API connection closed"),
                            Err(err) => log_api_error("API connection ended", &err),
                        }
                    }
                });
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_api_config_parsing() {
        let config = r#"
ubihome:
  name: "Test API Config"

api:
  port: 8053
  encryption:
    key: 'xiahAckHBW7BcKEQ6mRfasIW20Md9uMh/5PjrjbAhXQ='

"#;

        let api_module = UbiHomePlatform::new(config, "config.yml");
        assert!(api_module.is_ok(), "API module should parse successfully");

        let module = api_module.unwrap();

        // Check that the API config is parsed correctly
        assert_eq!(module.config.api.port, 8053, "Port should be 8053");
        assert_eq!(
            module.config.api.encryption.unwrap().key,
            Some("xiahAckHBW7BcKEQ6mRfasIW20Md9uMh/5PjrjbAhXQ=".to_string()),
            "Encryption key should be xiahAckHBW7BcKEQ6mRfasIW20Md9uMh/5PjrjbAhXQ="
        );
    }

    // Regression test for issue #178: the API encryption key is a pre-shared
    // credential and must never appear in any Debug/log output.
    #[test]
    fn test_encryption_key_is_never_in_debug_output() {
        const TEST_KEY: &str = "xiahAckHBW7BcKEQ6mRfasIW20Md9uMh/5PjrjbAhXQ=";
        let config = format!(
            r#"
ubihome:
  name: "Test API Config"

api:
  port: 8053
  encryption:
    key: '{TEST_KEY}'
"#
        );

        let module = UbiHomePlatform::new(&config, "config.yml").expect("should parse");

        // Debug of the encryption config, the api config and the whole core
        // config must all redact the key.
        let encryption_debug = format!("{:?}", module.config.api.encryption);
        let api_debug = format!("{:?}", module.config.api);
        let core_debug = format!("{:?}", module.config);

        for rendered in [&encryption_debug, &api_debug, &core_debug] {
            assert!(
                !rendered.contains(TEST_KEY),
                "encryption key leaked in Debug output: {rendered}"
            );
            assert!(
                rendered.contains("[REDACTED]"),
                "expected redaction marker in Debug output: {rendered}"
            );
        }

        // The key must still be usable programmatically.
        assert_eq!(
            module.config.api.encryption.and_then(|e| e.key),
            Some(TEST_KEY.to_string()),
        );
    }

    #[test]
    fn test_api_config_defaults() {
        let config = r#"
ubihome:
  name: "Test API Config"

api: {}
"#;

        let api_module = UbiHomePlatform::new(config, "config.yml");
        assert!(api_module.is_ok(), "API module should parse successfully");

        let module = api_module.unwrap();

        // Check that the API config uses defaults when empty object
        assert_eq!(module.config.api.port, 6053, "Port should default to 6053");
    }
}

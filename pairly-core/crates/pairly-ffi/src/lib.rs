//! UniFFI bindings exposing the Pairly node to Kotlin. Built as `libpairly_ffi.so` for Android
//! by `pairly-android/scripts/build-rust.sh`; Kotlin lives in package `dev.pairly.core.ffi`.
//!
//! The surface is deliberately coarse: one [`Node`] object, plain records/enums, and a few
//! foreign-implemented traits ([`EventListener`], [`SecretStore`] and one per feature area).
//! All async work runs on a private Tokio runtime, so Kotlin can call from any coroutine
//! dispatcher.

mod adb;
mod bluetooth;
mod media;
mod phone;

use std::fs::File;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Once, OnceLock};

use pairly_core::{
    CoreError, DeviceId, DeviceType, NodeConfig, NodeEvent, PairlyNode, PeerInfo, Platform,
    Registry, TransportKind,
};
use pairly_crypto::{CryptoError, IdentityKeypair, KEY_LEN, KeyStore};
use pairly_plugins::battery::{BatteryHost, BatteryPlugin, BatteryState};
use pairly_plugins::clipboard::{ClipboardHost, ClipboardPlugin};
use pairly_plugins::findmy::{FindMyHost, FindMyPlugin};
use pairly_plugins::notification::{
    Icon, Notification, NotificationAction, NotificationHost, NotificationPlugin,
};
use pairly_plugins::ping::PingPlugin;
use pairly_plugins::share::{ShareHost, SharePlugin, Transfer, TransferState};
use pairly_transport_lan::{LanConfig, LanTransport};
use pairly_transport_relay::{RelayConfig, RelayTransport};
use tokio::runtime::Runtime;
use tokio::sync::broadcast;
use tokio::task::AbortHandle;

use bluetooth::ForeignBluetooth;
pub use bluetooth::{BluetoothHandler, BluetoothSocket, bluetooth_service_uuid};
pub use media::{MediaActionData, MediaHandler, PlayerData};
pub use phone::{
    AttachmentData, ButtonActionData, CallActionData, CallStateData, CommandData, CommandHandler,
    ContactData, ContactsHandler, ConversationData, FilesHandler, KeyData, LaserActionData,
    MessageData, ModifiersData, MouseButtonData, OutgoingAttachmentData, PowerActionData,
    PowerHandler, ScreenInputData, SmsHandler, TelephonyHandler,
};

uniffi::setup_scaffolding!();

pub(crate) fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("pairly")
            .enable_all()
            .build()
            .expect("failed to start the Tokio runtime")
    })
}

fn init_logging() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        use tracing_subscriber::EnvFilter;
        use tracing_subscriber::prelude::*;
        let filter = EnvFilter::new("info,pairly_core=debug");
        #[cfg(target_os = "android")]
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(paranoid_android::layer("pairly").with_ansi(false))
            .try_init();
        #[cfg(not(target_os = "android"))]
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .try_init();
    });
}

// ----- errors ------------------------------------------------------------------------------

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum PairlyError {
    #[error("{reason}")]
    Failed { reason: String },
    #[error("not a device id: {id}")]
    InvalidDevice { id: String },
}

impl From<CoreError> for PairlyError {
    fn from(e: CoreError) -> Self {
        Self::Failed {
            reason: e.to_string(),
        }
    }
}

impl From<uniffi::UnexpectedUniFFICallbackError> for PairlyError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Failed { reason: e.reason }
    }
}

fn failed(e: impl std::fmt::Display) -> PairlyError {
    PairlyError::Failed {
        reason: e.to_string(),
    }
}

fn parse_id(id: &str) -> Result<DeviceId, PairlyError> {
    id.parse()
        .map_err(|_| PairlyError::InvalidDevice { id: id.to_owned() })
}

// ----- records and enums -------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DeviceKind {
    Desktop,
    Laptop,
    Phone,
    Tablet,
}

impl From<DeviceKind> for DeviceType {
    fn from(k: DeviceKind) -> Self {
        match k {
            DeviceKind::Desktop => Self::Desktop,
            DeviceKind::Laptop => Self::Laptop,
            DeviceKind::Phone => Self::Phone,
            DeviceKind::Tablet => Self::Tablet,
        }
    }
}

impl From<DeviceType> for DeviceKind {
    fn from(t: DeviceType) -> Self {
        match t {
            DeviceType::Desktop => Self::Desktop,
            DeviceType::Laptop => Self::Laptop,
            DeviceType::Phone => Self::Phone,
            DeviceType::Tablet => Self::Tablet,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Link {
    Lan,
    Bluetooth,
    Relay,
}

impl From<TransportKind> for Link {
    fn from(k: TransportKind) -> Self {
        match k {
            // The in-memory transport only exists in tests.
            TransportKind::Lan | TransportKind::Memory => Self::Lan,
            TransportKind::Bluetooth => Self::Bluetooth,
            TransportKind::Relay => Self::Relay,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct NodeOptions {
    pub name: String,
    pub kind: DeviceKind,
    /// App-private directory for the registry database.
    pub data_dir: String,
    /// UDP port for the LAN transport (a random one is used if it is taken).
    pub lan_port: u16,
    /// A relay of our own (`pairly-relay://…`). Usually `None`: the phone uses the relay its
    /// paired PC announces.
    pub relay: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// Known once paired.
    pub kind: Option<DeviceKind>,
    pub paired: bool,
    /// Paused: paired, but nothing passes either way until resumed.
    pub paused: bool,
    /// The active link, if connected.
    pub link: Option<Link>,
    pub rtt_ms: Option<u32>,
    /// Known while connected, for devices with a battery.
    pub battery: Option<BatteryData>,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum Event {
    DeviceDiscovered {
        id: String,
        name: Option<String>,
    },
    DeviceLost {
        id: String,
    },
    /// Show `code` and ask the user to confirm it matches the other screen.
    PairingRequested {
        id: String,
        name: String,
        code: String,
        incoming: bool,
    },
    Paired {
        id: String,
        name: String,
    },
    PairingFailed {
        id: String,
        reason: String,
    },
    Connected {
        id: String,
        link: Link,
    },
    Disconnected {
        id: String,
        reason: String,
    },
    Unpaired {
        id: String,
    },
    /// A paired device was paused or resumed.
    PauseChanged {
        id: String,
        paused: bool,
    },
    PingReceived {
        id: String,
        name: String,
        message: Option<String>,
    },
}

impl From<NodeEvent> for Event {
    fn from(e: NodeEvent) -> Self {
        match e {
            NodeEvent::DeviceDiscovered { id, name, .. } => Self::DeviceDiscovered {
                id: id.to_string(),
                name,
            },
            NodeEvent::DeviceLost { id } => Self::DeviceLost { id: id.to_string() },
            NodeEvent::PairingRequested {
                id,
                name,
                code,
                incoming,
            } => Self::PairingRequested {
                id: id.to_string(),
                name,
                code: code.to_string(),
                incoming,
            },
            NodeEvent::Paired { id, name } => Self::Paired {
                id: id.to_string(),
                name,
            },
            NodeEvent::PairingFailed { id, reason } => Self::PairingFailed {
                id: id.to_string(),
                reason,
            },
            NodeEvent::Connected { id, transport } => Self::Connected {
                id: id.to_string(),
                link: transport.into(),
            },
            NodeEvent::Disconnected { id, reason } => Self::Disconnected {
                id: id.to_string(),
                reason,
            },
            NodeEvent::Unpaired { id } => Self::Unpaired { id: id.to_string() },
            NodeEvent::PauseChanged { id, paused } => Self::PauseChanged {
                id: id.to_string(),
                paused,
            },
        }
    }
}

// ----- foreign-implemented traits -----------------------------------------------------------

/// Receives every node event. Called from Rust worker threads: hand off quickly.
#[uniffi::export(with_foreign)]
pub trait EventListener: Send + Sync {
    fn on_event(&self, event: Event);
}

/// Persists the 32-byte identity secret. On Android this is encrypted with a Keystore key.
#[uniffi::export(with_foreign)]
pub trait SecretStore: Send + Sync {
    fn load(&self) -> Result<Option<Vec<u8>>, PairlyError>;
    fn store(&self, secret: Vec<u8>) -> Result<(), PairlyError>;
}

struct ForeignKeyStore(Arc<dyn SecretStore>);

impl KeyStore for ForeignKeyStore {
    fn load(&self) -> Result<Option<IdentityKeypair>, CryptoError> {
        let Some(bytes) = self
            .0
            .load()
            .map_err(|e| CryptoError::KeyStore(e.to_string()))?
        else {
            return Ok(None);
        };
        let secret: [u8; KEY_LEN] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| CryptoError::KeyStore("stored identity has the wrong length".into()))?;
        Ok(Some(IdentityKeypair::from_secret(secret)))
    }

    fn store(&self, keypair: &IdentityKeypair) -> Result<(), CryptoError> {
        self.0
            .store(keypair.secret_bytes().to_vec())
            .map_err(|e| CryptoError::KeyStore(e.to_string()))
    }
}

/// Plugin callbacks become [`Event`]s; Kotlin decides how to surface them.
struct FfiPlatform {
    listener: Arc<dyn EventListener>,
}

impl Platform for FfiPlatform {
    fn ping_received(&self, from: &PeerInfo, message: Option<&str>) {
        self.listener.on_event(Event::PingReceived {
            id: from.id.to_string(),
            name: from.name.clone(),
            message: message.map(str::to_owned),
        });
    }
}

// ----- notifications -----------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct NotificationActionData {
    pub key: String,
    pub label: String,
}

/// Raw RGBA pixels (`width * height * 4` bytes, at most 128x128).
#[derive(Debug, Clone, uniffi::Record)]
pub struct IconData {
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct NotificationData {
    /// Stable per notification on its source device; updates reuse it.
    pub id: String,
    pub app: String,
    pub title: String,
    pub text: String,
    pub time_ms: u64,
    pub actions: Vec<NotificationActionData>,
    pub can_reply: bool,
    pub icon: Option<IconData>,
    pub silent: bool,
}

impl From<NotificationData> for Notification {
    fn from(n: NotificationData) -> Self {
        Self {
            id: n.id,
            app: n.app,
            title: n.title,
            text: n.text,
            time: n.time_ms,
            actions: n
                .actions
                .into_iter()
                .map(|a| NotificationAction {
                    key: a.key,
                    label: a.label,
                })
                .collect(),
            can_reply: n.can_reply,
            icon: n.icon.map(|i| Icon {
                width: i.width,
                height: i.height,
                rgba: i.rgba,
            }),
            silent: n.silent,
        }
    }
}

impl From<&Notification> for NotificationData {
    fn from(n: &Notification) -> Self {
        Self {
            id: n.id.clone(),
            app: n.app.clone(),
            title: n.title.clone(),
            text: n.text.clone(),
            time_ms: n.time,
            actions: n
                .actions
                .iter()
                .map(|a| NotificationActionData {
                    key: a.key.clone(),
                    label: a.label.clone(),
                })
                .collect(),
            can_reply: n.can_reply,
            icon: n.icon.as_ref().map(|i| IconData {
                width: i.width,
                height: i.height,
                rgba: i.rgba.clone(),
            }),
            silent: n.silent,
        }
    }
}

/// Implemented in Kotlin: shows mirrors from other devices and acts on the phone's own
/// notifications when a paired device asks. Called on Rust threads: hand off quickly.
#[uniffi::export(with_foreign)]
pub trait NotificationHandler: Send + Sync {
    fn show(&self, from_id: String, from_name: String, notification: NotificationData);
    fn remove(&self, from_id: String, id: String);
    /// `from_id` has exactly these notifications showing: drop other mirrors from it.
    fn sync(&self, from_id: String, active: Vec<String>);
    fn dismiss_local(&self, id: String);
    fn action_local(&self, id: String, action: String);
    fn reply_local(&self, id: String, text: String);
}

struct ForeignNotificationHost(Arc<dyn NotificationHandler>);

impl NotificationHost for ForeignNotificationHost {
    fn show(&self, from: &PeerInfo, notification: &Notification) {
        self.0
            .show(from.id.to_string(), from.name.clone(), notification.into());
    }
    fn remove(&self, from: &PeerInfo, id: &str) {
        self.0.remove(from.id.to_string(), id.to_owned());
    }
    fn sync(&self, from: &PeerInfo, active: &[String]) {
        self.0.sync(from.id.to_string(), active.to_vec());
    }
    fn dismiss_local(&self, id: &str) {
        self.0.dismiss_local(id.to_owned());
    }
    fn action_local(&self, id: &str, action: &str) {
        self.0.action_local(id.to_owned(), action.to_owned());
    }
    fn reply_local(&self, id: &str, text: &str) {
        self.0.reply_local(id.to_owned(), text.to_owned());
    }
}

// ----- clipboard, battery, find my phone ---------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct BatteryData {
    pub percent: u8,
    pub charging: bool,
}

impl From<BatteryState> for BatteryData {
    fn from(b: BatteryState) -> Self {
        Self {
            percent: b.percent,
            charging: b.charging,
        }
    }
}

impl From<BatteryData> for BatteryState {
    fn from(b: BatteryData) -> Self {
        Self {
            percent: b.percent,
            charging: b.charging,
        }
    }
}

/// Implemented in Kotlin: device-level features. Called on Rust threads: hand off quickly.
#[uniffi::export(with_foreign)]
pub trait DeviceHandler: Send + Sync {
    /// Put text from a paired device on the clipboard.
    fn set_clipboard(&self, from_id: String, from_name: String, text: String);
    /// Put an image from a paired device on the clipboard (`mime` like `image/png`).
    fn set_clipboard_image(&self, from_id: String, from_name: String, mime: String, data: Vec<u8>);
    /// Start or stop ringing (find my phone).
    fn ring(&self, from_id: String, from_name: String, on: bool);
    /// The phone's battery right now.
    fn battery(&self) -> Option<BatteryData>;
    /// A paired device reported its battery.
    fn peer_battery(
        &self,
        from_id: String,
        from_name: String,
        state: BatteryData,
        previous: Option<BatteryData>,
    );
}

struct ForeignDeviceHost(Arc<dyn DeviceHandler>);

impl ClipboardHost for ForeignDeviceHost {
    fn set_clipboard(&self, from: &PeerInfo, text: &str) {
        self.0
            .set_clipboard(from.id.to_string(), from.name.clone(), text.to_owned());
    }

    fn set_clipboard_image(&self, from: &PeerInfo, mime: &str, data: &[u8]) {
        self.0.set_clipboard_image(
            from.id.to_string(),
            from.name.clone(),
            mime.to_owned(),
            data.to_vec(),
        );
    }
}

impl BatteryHost for ForeignDeviceHost {
    fn current(&self) -> Option<BatteryState> {
        self.0.battery().map(Into::into)
    }
    fn peer_changed(&self, from: &PeerInfo, state: BatteryState, previous: Option<BatteryState>) {
        self.0.peer_battery(
            from.id.to_string(),
            from.name.clone(),
            state.into(),
            previous.map(Into::into),
        );
    }
}

impl FindMyHost for ForeignDeviceHost {
    fn ring(&self, from: &PeerInfo, on: bool) {
        self.0.ring(from.id.to_string(), from.name.clone(), on);
    }
}

// ----- sharing -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum TransferStatus {
    /// Incoming: waiting for the user to accept. Outgoing: waiting for the other device.
    Waiting,
    Running,
    Done,
    Failed {
        reason: String,
    },
    Cancelled,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct TransferData {
    pub id: u64,
    pub device_id: String,
    pub device_name: String,
    pub incoming: bool,
    /// A plain file name, safe to create.
    pub name: String,
    pub size: u64,
    pub mime: Option<String>,
    /// Bytes the receiver has confirmed.
    pub bytes: u64,
    pub status: TransferStatus,
}

impl From<&Transfer> for TransferData {
    fn from(t: &Transfer) -> Self {
        Self {
            id: t.id,
            device_id: t.peer.to_string(),
            device_name: t.peer_name.clone(),
            incoming: t.incoming,
            name: t.name.clone(),
            size: t.size,
            mime: t.mime.clone(),
            bytes: t.bytes,
            status: match &t.state {
                TransferState::Waiting => TransferStatus::Waiting,
                TransferState::Running => TransferStatus::Running,
                TransferState::Done => TransferStatus::Done,
                TransferState::Failed(reason) => TransferStatus::Failed {
                    reason: reason.clone(),
                },
                TransferState::Cancelled => TransferStatus::Cancelled,
            },
        }
    }
}

/// Implemented in Kotlin: files, links and text from paired devices. Called on Rust threads
/// (including per-transfer I/O threads): hand off quickly.
#[uniffi::export(with_foreign)]
pub trait ShareHandler: Send + Sync {
    /// A device offers a file: answer with [`Node::accept_transfer`] or
    /// [`Node::cancel_transfer`].
    fn file_offered(&self, transfer: TransferData);
    /// Progress (at most every 250 ms) or a state change. An incoming transfer that is `Done`
    /// is complete, verified and closed; after `Failed` or `Cancelled` delete the partial file.
    fn transfer_changed(&self, transfer: TransferData);
    /// `url` is only true for `http(s)` links.
    fn text_received(&self, from_id: String, from_name: String, text: String, url: bool);
}

struct ForeignShareHost(Arc<dyn ShareHandler>);

impl ShareHost for ForeignShareHost {
    fn file_offered(&self, transfer: &Transfer) {
        self.0.file_offered(transfer.into());
    }
    fn transfer_changed(&self, transfer: &Transfer) {
        self.0.transfer_changed(transfer.into());
    }
    fn text_received(&self, from: &PeerInfo, text: &str, url: bool) {
        self.0
            .text_received(from.id.to_string(), from.name.clone(), text.to_owned(), url);
    }
}

/// Take ownership of a file descriptor that Kotlin detached from a `ParcelFileDescriptor`.
fn file_from_fd(fd: i32) -> Result<File, PairlyError> {
    if fd < 0 {
        return Err(failed("invalid file descriptor"));
    }
    // SAFETY: Kotlin hands over a valid descriptor it no longer owns (`detachFd()`), so this is
    // its only owner and closing it on drop is correct.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

// ----- browsing another device's files -----------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct FileEntryData {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub modified_ms: i64,
}

impl From<pairly_plugins::files::Entry> for FileEntryData {
    fn from(e: pairly_plugins::files::Entry) -> Self {
        Self {
            name: e.name,
            dir: e.dir,
            size: e.size,
            modified_ms: e.modified_ms,
        }
    }
}

/// Implemented in Kotlin: how a download is going (bytes so far, of about `total`). Called on a
/// Rust thread.
#[uniffi::export(with_foreign)]
pub trait DownloadProgress: Send + Sync {
    fn progress(&self, done: u64, total: u64);
}

// ----- the node ----------------------------------------------------------------------------

#[derive(uniffi::Object)]
pub struct Node {
    inner: PairlyNode,
    notifications: Arc<NotificationPlugin>,
    clipboard: Arc<ClipboardPlugin>,
    battery: Arc<BatteryPlugin>,
    findmy: Arc<FindMyPlugin>,
    share: Arc<SharePlugin>,
    bluetooth: Arc<ForeignBluetooth>,
    media: Arc<pairly_plugins::media::MediaPlugin>,
    telephony: Arc<pairly_plugins::telephony::TelephonyPlugin>,
    sms: Arc<pairly_plugins::sms::SmsPlugin>,
    commands: Arc<pairly_plugins::command::CommandPlugin>,
    input: Arc<pairly_plugins::input::InputPlugin>,
    power: Arc<pairly_plugins::power::PowerPlugin>,
    screen: Arc<pairly_plugins::screen::ScreenPlugin>,
    camera: Arc<pairly_plugins::camera::CameraPlugin>,
    files: Arc<pairly_plugins::files::FilesPlugin>,
    forward: AbortHandle,
}

/// Everything Kotlin implements, collected before the node starts:
/// `NodeSetup(options, secrets, listener)`, one call per feature handler, then [`NodeSetup::start`].
#[derive(uniffi::Object)]
pub struct NodeSetup {
    parts: std::sync::Mutex<Parts>,
}

struct Parts {
    options: NodeOptions,
    secrets: Arc<dyn SecretStore>,
    listener: Arc<dyn EventListener>,
    notifications: Option<Arc<dyn NotificationHandler>>,
    device: Option<Arc<dyn DeviceHandler>>,
    share: Option<Arc<dyn ShareHandler>>,
    bluetooth: Option<Arc<dyn BluetoothHandler>>,
    media: Option<Arc<dyn MediaHandler>>,
    sms: Option<Arc<dyn SmsHandler>>,
    commands: Option<Arc<dyn CommandHandler>>,
    telephony: Option<Arc<dyn TelephonyHandler>>,
    contacts: Option<Arc<dyn ContactsHandler>>,
    files: Option<Arc<dyn FilesHandler>>,
    power: Option<Arc<dyn PowerHandler>>,
    screen: Option<Arc<dyn phone::ScreenHandler>>,
    camera: Option<Arc<dyn phone::CameraHandler>>,
}

fn missing(what: &str) -> PairlyError {
    failed(format!("NodeSetup: no {what} handler"))
}

#[uniffi::export]
impl NodeSetup {
    #[uniffi::constructor]
    pub fn new(
        options: NodeOptions,
        secrets: Arc<dyn SecretStore>,
        listener: Arc<dyn EventListener>,
    ) -> Arc<Self> {
        Arc::new(Self {
            parts: std::sync::Mutex::new(Parts {
                options,
                secrets,
                listener,
                notifications: None,
                device: None,
                share: None,
                bluetooth: None,
                media: None,
                sms: None,
                commands: None,
                telephony: None,
                contacts: None,
                files: None,
                power: None,
                screen: None,
                camera: None,
            }),
        })
    }

    pub fn notifications(&self, handler: Arc<dyn NotificationHandler>) {
        self.lock().notifications = Some(handler);
    }

    pub fn device(&self, handler: Arc<dyn DeviceHandler>) {
        self.lock().device = Some(handler);
    }

    pub fn share(&self, handler: Arc<dyn ShareHandler>) {
        self.lock().share = Some(handler);
    }

    pub fn bluetooth(&self, handler: Arc<dyn BluetoothHandler>) {
        self.lock().bluetooth = Some(handler);
    }

    pub fn media(&self, handler: Arc<dyn MediaHandler>) {
        self.lock().media = Some(handler);
    }

    pub fn sms(&self, handler: Arc<dyn SmsHandler>) {
        self.lock().sms = Some(handler);
    }

    pub fn commands(&self, handler: Arc<dyn CommandHandler>) {
        self.lock().commands = Some(handler);
    }

    pub fn telephony(&self, handler: Arc<dyn TelephonyHandler>) {
        self.lock().telephony = Some(handler);
    }

    pub fn contacts(&self, handler: Arc<dyn ContactsHandler>) {
        self.lock().contacts = Some(handler);
    }

    pub fn files(&self, handler: Arc<dyn FilesHandler>) {
        self.lock().files = Some(handler);
    }

    pub fn camera(&self, handler: Arc<dyn phone::CameraHandler>) {
        self.lock().camera = Some(handler);
    }

    pub fn screen(&self, handler: Arc<dyn phone::ScreenHandler>) {
        self.lock().screen = Some(handler);
    }

    pub fn power(&self, handler: Arc<dyn PowerHandler>) {
        self.lock().power = Some(handler);
    }

    /// Start the node. Call [`Node::shutdown`] when the service stops.
    pub async fn start(&self) -> Result<Arc<Node>, PairlyError> {
        init_logging();
        let parts = {
            let p = self.lock();
            Parts {
                options: p.options.clone(),
                secrets: p.secrets.clone(),
                listener: p.listener.clone(),
                notifications: p.notifications.clone(),
                device: p.device.clone(),
                share: p.share.clone(),
                bluetooth: p.bluetooth.clone(),
                media: p.media.clone(),
                sms: p.sms.clone(),
                commands: p.commands.clone(),
                telephony: p.telephony.clone(),
                contacts: p.contacts.clone(),
                files: p.files.clone(),
                power: p.power.clone(),
                screen: p.screen.clone(),
                camera: p.camera.clone(),
            }
        };
        let task = runtime().spawn(start(parts));
        Ok(Arc::new(task.await.map_err(failed)??))
    }
}

impl NodeSetup {
    fn lock(&self) -> std::sync::MutexGuard<'_, Parts> {
        self.parts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

async fn start(parts: Parts) -> Result<Node, PairlyError> {
    let Parts {
        options,
        secrets,
        listener,
        ..
    } = parts;
    let notifications = parts
        .notifications
        .ok_or_else(|| missing("notifications"))?;
    let device = parts.device.ok_or_else(|| missing("device"))?;
    let share = parts.share.ok_or_else(|| missing("share"))?;
    let bluetooth = parts.bluetooth.ok_or_else(|| missing("bluetooth"))?;
    let media = parts.media.ok_or_else(|| missing("media"))?;
    let sms = parts.sms.ok_or_else(|| missing("sms"))?;
    let commands = parts.commands.ok_or_else(|| missing("commands"))?;
    let calls = parts.telephony.ok_or_else(|| missing("telephony"))?;
    let contacts = parts.contacts.ok_or_else(|| missing("contacts"))?;
    let files = parts.files.ok_or_else(|| missing("files"))?;
    let files = pairly_plugins::files::FilesPlugin::new(Arc::new(phone::ForeignFiles(files)));
    let screen = pairly_plugins::screen::ScreenPlugin::new(Arc::new(phone::ForeignScreen(
        parts.screen.ok_or_else(|| missing("screen"))?,
    )));
    let camera = pairly_plugins::camera::CameraPlugin::new(Arc::new(phone::ForeignCamera(
        parts.camera.ok_or_else(|| missing("camera"))?,
    )));
    let power = pairly_plugins::power::PowerPlugin::new(Arc::new(phone::ForeignPower(
        parts.power.ok_or_else(|| missing("power"))?,
    )));

    let data_dir = PathBuf::from(&options.data_dir);
    let notifications = NotificationPlugin::new(Arc::new(ForeignNotificationHost(notifications)));
    let device_host = Arc::new(ForeignDeviceHost(device));
    let clipboard = ClipboardPlugin::new(device_host.clone());
    let battery = BatteryPlugin::new(device_host.clone());
    let findmy = FindMyPlugin::new(device_host);
    let share = SharePlugin::new(Arc::new(ForeignShareHost(share)));
    let bluetooth = ForeignBluetooth::new(bluetooth);
    let media = pairly_plugins::media::MediaPlugin::new(Arc::new(media::ForeignMediaHost(media)));
    let telephony =
        pairly_plugins::telephony::TelephonyPlugin::new(Arc::new(phone::ForeignCalls(calls)));
    let contacts =
        pairly_plugins::contacts::ContactsPlugin::new(Arc::new(phone::ForeignContacts(contacts)));
    let sms = pairly_plugins::sms::SmsPlugin::new(Arc::new(phone::ForeignSms(sms)));
    let commands =
        pairly_plugins::command::CommandPlugin::new(Arc::new(phone::ForeignCommands(commands)));
    let input = pairly_plugins::input::InputPlugin::new(Arc::new(phone::NoInput));
    let mut config = NodeConfig::new(options.name, options.kind.into());
    config.relay = options.relay.filter(|r| !r.trim().is_empty());
    let node = PairlyNode::builder(config)
        .keystore(Arc::new(ForeignKeyStore(secrets)))
        .registry(Registry::open(&data_dir.join("registry.db"))?)
        .platform(Arc::new(FfiPlatform {
            listener: listener.clone(),
        }))
        .transport(LanTransport::new(LanConfig {
            port: options.lan_port,
            mdns: true,
        }))
        // Only while a device has no LAN link: an idle relay connection costs battery.
        .transport(RelayTransport::new(RelayConfig {
            only_when_needed: true,
        }))
        .transport(bluetooth.clone())
        .plugin(Arc::new(PingPlugin))
        .plugin(notifications.clone())
        .plugin(clipboard.clone())
        .plugin(battery.clone())
        .plugin(findmy.clone())
        .plugin(share.clone())
        .plugin(media.clone())
        .plugin(telephony.clone())
        .plugin(sms.clone())
        .plugin(commands.clone())
        .plugin(input.clone())
        .plugin(contacts)
        .plugin(files.clone())
        .plugin(power.clone())
        .plugin(screen.clone())
        .plugin(camera.clone())
        .start()
        .await?;
    let mut events = node.subscribe();
    let forward = tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => listener.on_event(event.into()),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    Ok(Node {
        inner: node,
        notifications,
        clipboard,
        battery,
        findmy,
        share,
        bluetooth,
        media,
        telephony,
        sms,
        commands,
        input,
        power,
        screen,
        camera,
        files,
        forward: forward.abort_handle(),
    })
}

#[uniffi::export]
impl Node {
    pub fn device_id(&self) -> String {
        self.inner.device_id().to_string()
    }

    pub fn name(&self) -> String {
        self.inner.name().to_owned()
    }

    /// Paired devices first, then discovered ones.
    pub fn devices(&self) -> Result<Vec<Device>, PairlyError> {
        Ok(self
            .inner
            .devices()?
            .into_iter()
            .map(|d| Device {
                id: d.id.to_string(),
                name: d.name,
                kind: d.device_type.map(Into::into),
                paired: d.paired,
                paused: d.paused,
                link: d.link.map(Into::into),
                rtt_ms: d
                    .rtt
                    .map(|r| u32::try_from(r.as_millis()).unwrap_or(u32::MAX).max(1)),
                battery: self.battery.peer_state(d.id).map(Into::into),
            })
            .collect())
    }

    /// Pause a paired device (no connection either way) or resume it.
    pub async fn set_paused(&self, id: String, paused: bool) -> Result<(), PairlyError> {
        let (node, id) = (self.inner.clone(), parse_id(&id)?);
        runtime()
            .spawn(async move { node.set_paused(id, paused).await })
            .await
            .map_err(failed)??;
        Ok(())
    }

    pub async fn request_pair(&self, id: String) -> Result<(), PairlyError> {
        let (node, id) = (self.inner.clone(), parse_id(&id)?);
        runtime()
            .spawn(async move { node.request_pair(id).await })
            .await
            .map_err(failed)??;
        Ok(())
    }

    /// Pair with the device whose QR code was scanned. Resolves once paired.
    pub async fn pair_from_qr(&self, uri: String) -> Result<(), PairlyError> {
        let node = self.inner.clone();
        runtime()
            .spawn(async move { node.pair_from_qr(&uri).await })
            .await
            .map_err(failed)??;
        Ok(())
    }

    pub fn confirm_pair(&self, id: String, accept: bool) -> Result<(), PairlyError> {
        Ok(self.inner.confirm_pair(parse_id(&id)?, accept)?)
    }

    pub fn unpair(&self, id: String) -> Result<(), PairlyError> {
        Ok(self.inner.unpair(parse_id(&id)?)?)
    }

    pub fn ping(&self, id: String, message: Option<String>) -> Result<(), PairlyError> {
        let packet = pairly_plugins::ping::packet(message)?;
        self.inner.send(parse_id(&id)?, packet)?;
        Ok(())
    }

    /// Send text to one device's clipboard.
    pub fn send_clipboard(&self, device: String, text: String) -> Result<(), PairlyError> {
        Ok(self.clipboard.send_to(parse_id(&device)?, &text)?)
    }

    /// Send text to every connected device's clipboard (skipped if it was just received).
    pub fn clipboard_changed(&self, text: String) {
        self.clipboard.local_changed(&text);
    }

    /// Put an image on a device's clipboard (`mime` like `image/png`).
    pub fn send_clipboard_image(
        &self,
        device: String,
        mime: String,
        data: Vec<u8>,
    ) -> Result<(), PairlyError> {
        Ok(self
            .clipboard
            .send_image_to(parse_id(&device)?, &mime, &data)?)
    }

    /// Ask a device to start or stop ringing.
    /// Lock a PC's screen, or power it off or restart it; resolves once it has (or said why
    /// not).
    pub async fn power(&self, device: String, action: PowerActionData) -> Result<(), PairlyError> {
        use pairly_plugins::power::PowerAction;
        let (power, id) = (self.power.clone(), parse_id(&device)?);
        let action = match action {
            PowerActionData::Lock => PowerAction::Lock,
            PowerActionData::PowerOff => PowerAction::PowerOff,
            PowerActionData::Restart => PowerAction::Restart,
        };
        runtime()
            .spawn(async move { power.request(id, action).await })
            .await
            .map_err(failed)?
            .map_err(|e| match e {
                CoreError::Transport(why) => failed(why),
                other => other.into(),
            })
    }

    pub fn ring(&self, device: String, on: bool) -> Result<(), PairlyError> {
        Ok(self.findmy.ring(parse_id(&device)?, on)?)
    }

    /// The phone's battery changed.
    pub fn battery_changed(&self, state: BatteryData) {
        self.battery.local_changed(state.into());
    }

    /// One of the phone's notifications appeared or changed.
    pub fn notification_posted(&self, notification: NotificationData) {
        self.notifications.posted(notification.into());
    }

    /// One of the phone's notifications went away.
    pub fn notification_removed(&self, id: String) {
        self.notifications.removed(&id);
    }

    /// The user dismissed a mirror of `device`'s notification.
    pub fn mirror_dismissed(&self, device: String, id: String) -> Result<(), PairlyError> {
        Ok(self
            .notifications
            .request_dismiss(parse_id(&device)?, &id)?)
    }

    pub fn mirror_action(
        &self,
        device: String,
        id: String,
        action: String,
    ) -> Result<(), PairlyError> {
        Ok(self
            .notifications
            .request_action(parse_id(&device)?, &id, &action)?)
    }

    pub fn mirror_reply(
        &self,
        device: String,
        id: String,
        text: String,
    ) -> Result<(), PairlyError> {
        Ok(self
            .notifications
            .request_reply(parse_id(&device)?, &id, &text)?)
    }

    /// Send a link (`url`) or text to a device.
    pub fn send_text(&self, device: String, text: String, url: bool) -> Result<(), PairlyError> {
        Ok(self.share.send_text(parse_id(&device)?, &text, url)?)
    }

    /// Offer a file to a device. Takes ownership of `fd` (a seekable, readable descriptor).
    /// Returns the transfer id.
    pub fn send_file(
        &self,
        device: String,
        fd: i32,
        name: String,
        mime: Option<String>,
    ) -> Result<u64, PairlyError> {
        let file = file_from_fd(fd)?;
        Ok(self
            .share
            .send_file(parse_id(&device)?, file, &name, mime.as_deref())?)
    }

    /// Accept an offered file into `fd` (a writable, seekable descriptor; takes ownership).
    pub fn accept_transfer(&self, id: u64, fd: i32) -> Result<(), PairlyError> {
        let file = file_from_fd(fd)?;
        Ok(self.share.accept(id, file)?)
    }

    /// Cancel a transfer or decline an offer.
    pub fn cancel_transfer(&self, id: u64) -> Result<(), PairlyError> {
        Ok(self.share.cancel(id)?)
    }

    /// Transfers that haven't finished.
    pub fn transfers(&self) -> Vec<TransferData> {
        self.share.transfers().iter().map(Into::into).collect()
    }

    /// The phone's media players changed: Rust asks [`MediaHandler::players`] and tells peers.
    pub fn media_changed(&self) {
        self.media.local_changed();
    }

    /// Control a paired device's player.
    pub fn media_command(
        &self,
        device: String,
        player: String,
        action: MediaActionData,
    ) -> Result<(), PairlyError> {
        Ok(self
            .media
            .command(parse_id(&device)?, &player, action.into())?)
    }

    /// A call on the phone changed (tells every connected device).
    pub fn call_changed(
        &self,
        state: CallStateData,
        number: Option<String>,
        contact: Option<String>,
    ) -> Result<(), PairlyError> {
        Ok(self
            .telephony
            .report(&phone::call_event(state, number, contact))?)
    }

    /// A text arrived on (or was sent from) the phone.
    pub fn sms_new(&self, message: MessageData, name: Option<String>) {
        self.sms.new_message(message.into(), name);
    }

    /// Tell the PCs how sending a text went (a picture message reports once the carrier
    /// answers).
    pub fn sms_status(&self, ok: bool, detail: String) {
        self.sms.report(ok, &detail);
    }

    /// Run one of a PC's commands (an id from `CommandHandler::peer_commands`).
    pub fn run_command(&self, device: String, id: String) -> Result<(), PairlyError> {
        Ok(self.commands.run(parse_id(&device)?, &id)?)
    }

    /// Touchpad movement and scrolling.
    pub fn input_pointer(
        &self,
        device: String,
        dx: f32,
        dy: f32,
        scroll_x: f32,
        scroll_y: f32,
    ) -> Result<(), PairlyError> {
        Ok(self.input.pointer(
            parse_id(&device)?,
            phone::motion(dx, dy, scroll_x, scroll_y),
        )?)
    }

    pub fn input_button(
        &self,
        device: String,
        button: MouseButtonData,
        action: ButtonActionData,
    ) -> Result<(), PairlyError> {
        Ok(self
            .input
            .button(parse_id(&device)?, phone::button(button, action))?)
    }

    /// The laser pointer on a PC's screen: show it, move it by a fraction of the screen
    /// (`dx`, `dy`, from the gyroscope), hide it.
    /// Ask a PC to show its screen here (`start`), or stop. Same Wi-Fi or the relay.
    /// A folder's entries on another device (`""` is the top of what it shares): folders
    /// first, then by name.
    pub async fn files_list(
        &self,
        device: String,
        path: String,
    ) -> Result<Vec<FileEntryData>, PairlyError> {
        let (files, peer) = (self.files.clone(), parse_id(&device)?);
        let entries = runtime()
            .spawn(async move { files.list(peer, &path).await })
            .await
            .map_err(failed)??;
        Ok(entries.into_iter().map(Into::into).collect())
    }

    /// Download a file from another device into `fd` (a writable descriptor; this takes
    /// ownership). `size` is its size as listed. Returns the bytes written.
    pub async fn files_download(
        &self,
        device: String,
        path: String,
        size: u64,
        fd: i32,
        progress: Arc<dyn DownloadProgress>,
    ) -> Result<u64, PairlyError> {
        use std::io::Write;
        let (files, peer) = (self.files.clone(), parse_id(&device)?);
        let mut out = file_from_fd(fd)?;
        runtime()
            .spawn(async move {
                let done = files
                    .download(
                        peer,
                        &path,
                        size,
                        |data| out.write_all(data),
                        |done| progress.progress(done, size.max(done)),
                    )
                    .await?;
                out.sync_all()?;
                Ok::<_, CoreError>(done)
            })
            .await
            .map_err(failed)?
            .map_err(Into::into)
    }

    /// Ask a PC to show its screen here (or to stop).
    pub fn screen_request(&self, device: String, start: bool) -> Result<(), PairlyError> {
        use pairly_plugins::screen::ScreenAction;
        let action = if start {
            ScreenAction::Start
        } else {
            ScreenAction::Stop
        };
        Ok(self.screen.request(parse_id(&device)?, action)?)
    }

    /// Control the PC's screen being watched: taps, drags, scrolling, keys, text.
    pub fn screen_input(&self, device: String, input: ScreenInputData) -> Result<(), PairlyError> {
        Ok(self.screen.input(parse_id(&device)?, input.try_into()?)?)
    }

    /// The user chose another resolution for watching (see `ScreenHandler::viewer_resolution`):
    /// a PC's screen being watched changes to it.
    pub fn screen_resolution_changed(&self) {
        self.screen.resolution_changed();
    }

    /// Whether `device` is reached through the internet relay.
    pub fn screen_over_internet(&self, device: String) -> Result<bool, PairlyError> {
        Ok(self.screen.over_internet(parse_id(&device)?))
    }

    /// This phone's screen recording started (`width` × `height` pixels): tell the PC.
    /// `live`: touches, scrolling and shortcuts can be performed as they happen.
    pub fn screen_started(
        &self,
        device: String,
        width: u32,
        height: u32,
        live: bool,
    ) -> Result<(), PairlyError> {
        let screen = pairly_plugins::screen::ScreenStarted {
            width,
            height,
            live,
            resizable: true,
        };
        Ok(self.screen.started(parse_id(&device)?, screen)?)
    }

    /// One encoded H.264 access unit for the PC (`key`: a key frame; `config`: SPS/PPS).
    /// Returns what the encoder should do now.
    pub fn screen_frame(
        &self,
        device: String,
        data: Vec<u8>,
        key: bool,
        config: bool,
    ) -> Result<phone::ScreenFeedbackData, PairlyError> {
        let frame = pairly_plugins::screen::ScreenFrame { data, key, config };
        Ok(self.screen.frame(parse_id(&device)?, &frame)?.into())
    }

    /// The camera is filming for a PC (`width` × `height` pixels).
    pub fn camera_started(
        &self,
        device: String,
        width: u32,
        height: u32,
    ) -> Result<(), PairlyError> {
        Ok(self.camera.started(parse_id(&device)?, width, height)?)
    }

    /// One encoded H.264 access unit of the camera. Returns `true` when the encoder should
    /// make a key frame now (the link fell behind).
    pub fn camera_frame(
        &self,
        device: String,
        data: Vec<u8>,
        key: bool,
        config: bool,
    ) -> Result<bool, PairlyError> {
        let frame = pairly_plugins::screen::ScreenFrame { data, key, config };
        Ok(self.camera.frame(parse_id(&device)?, &frame)?)
    }

    /// The camera stopped filming for a PC, and why.
    pub fn camera_stopped(&self, device: String, reason: String) -> Result<(), PairlyError> {
        Ok(self.camera.stopped(parse_id(&device)?, &reason)?)
    }

    /// The phone's sound while sharing its screen: 16-bit little-endian samples, channels
    /// interleaved.
    pub fn screen_audio(
        &self,
        device: String,
        rate: u32,
        channels: u8,
        data: Vec<u8>,
    ) -> Result<(), PairlyError> {
        let audio = pairly_plugins::screen::ScreenAudio {
            rate,
            channels,
            data,
        };
        Ok(self.screen.audio(parse_id(&device)?, &audio)?)
    }

    /// Sharing ended on this phone (or never started), and why.
    pub fn screen_stopped(&self, device: String, reason: String) -> Result<(), PairlyError> {
        Ok(self.screen.stopped(parse_id(&device)?, &reason)?)
    }

    pub fn input_laser(
        &self,
        device: String,
        action: LaserActionData,
        dx: f32,
        dy: f32,
    ) -> Result<(), PairlyError> {
        Ok(self
            .input
            .laser(parse_id(&device)?, phone::laser(action, dx, dy))?)
    }

    /// Type `text`, or press one special `key`, with `modifiers` held.
    pub fn input_key(
        &self,
        device: String,
        text: Option<String>,
        key: Option<KeyData>,
        modifiers: ModifiersData,
    ) -> Result<(), PairlyError> {
        Ok(self
            .input
            .key(parse_id(&device)?, &phone::key(text, key, modifiers))?)
    }

    /// A paired device connected to the app's Bluetooth server socket.
    pub fn bluetooth_incoming(&self, socket: Arc<dyn BluetoothSocket>, address: String) {
        self.bluetooth.incoming(socket, address);
    }

    /// Call when the OS reports a network change or the app returns to the foreground.
    pub async fn network_changed(&self) {
        let node = self.inner.clone();
        let _ = runtime()
            .spawn(async move { node.network_changed().await })
            .await;
    }

    pub async fn shutdown(&self) {
        self.forward.abort();
        let node = self.inner.clone();
        let _ = runtime().spawn(async move { node.shutdown().await }).await;
    }
}

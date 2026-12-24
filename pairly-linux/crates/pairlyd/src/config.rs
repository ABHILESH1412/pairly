//! `config.toml`, by default at `$XDG_CONFIG_HOME/pairly/config.toml`. Every key is optional.
//!
//! ```toml
//! name = "My Laptop"          # default: hostname
//! device_type = "laptop"      # default: laptop if a battery exists, else desktop
//! data_dir = "/path"          # default: $XDG_DATA_HOME/pairly
//! bus_name = "io.github.abhilesh1412.Pairly.Daemon"
//! tray = true                 # show a tray icon
//!
//! [lan]
//! port = 47100
//! mdns = true
//! enabled = true              # false: no LAN at all (only the relay)
//!
//! [clipboard]
//! auto = true                 # send this PC's clipboard on every copy
//!
//! [input]
//! backend = "auto"            # remote input: auto, wayland, portal or uinput
//!
//! [telephony]
//! pause_media = true          # pause this PC's music while the phone rings or is in a call
//!
//! [power]
//! from_phone = true           # paired phones may lock, power off or restart this PC
//!
//! [screen]
//! share_with_phones = true    # paired phones and PCs may view and control this screen
//!
//! [bluetooth]
//! enabled = true              # reach bonded devices over Bluetooth when there is no network
//!
//! [relay]
//! address = "wss://TOKEN@pairly-relay.NAME.workers.dev"           # your pairly-relay-worker, or
//!                                                                  # pairly-relay://TOKEN@host:47200/PIN
//!                                                                  # (printed by pairly-relay)
//! padding = true              # hide exact message sizes from the relay (256-byte steps)
//!
//! [files]
//! share = false               # paired devices may browse this folder and download from it
//! folder = "~"                # (hidden files are never shared)
//! allow_changes = false       # ...and upload, rename and delete there
//!
//! [share]
//! download_dir = "~/Downloads/Pairly"   # default: the XDG download folder
//! auto_accept = true          # take files from paired devices without asking
//! open_urls = true            # open received links right away (else: a notification)
//!
//! [notifications]
//! send = true                 # forward this PC's notifications
//! show = true                 # show notifications from paired devices
//! ignore_apps = ["Spotify"]   # app names never forwarded
//! reply = "auto"              # "inline", "dialog" or "auto" (inline when the server allows)
//! dismiss_on_phone = true     # closing a phone's notification here clears it on the phone
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use pairly_core::DeviceType;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    name: Option<String>,
    device_type: Option<String>,
    data_dir: Option<PathBuf>,
    bus_name: Option<String>,
    tray: Option<bool>,
    #[serde(default)]
    lan: LanFile,
    #[serde(default)]
    notifications: NotificationsFile,
    #[serde(default)]
    clipboard: ClipboardFile,
    #[serde(default)]
    share: ShareFile,
    #[serde(default)]
    relay: RelayFile,
    #[serde(default)]
    bluetooth: BluetoothFile,
    #[serde(default)]
    telephony: TelephonyFile,
    #[serde(default)]
    input: InputFile,
    #[serde(default)]
    power: PowerFile,
    #[serde(default)]
    screen: ScreenFile,
    #[serde(default)]
    files: FilesFile,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilesFile {
    share: Option<bool>,
    folder: Option<PathBuf>,
    allow_changes: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PowerFile {
    from_phone: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScreenFile {
    share_with_phones: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputFile {
    backend: Option<crate::input::BackendChoice>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TelephonyFile {
    pause_media: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BluetoothFile {
    enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RelayFile {
    address: Option<String>,
    padding: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShareFile {
    download_dir: Option<PathBuf>,
    auto_accept: Option<bool>,
    open_urls: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipboardFile {
    auto: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationsFile {
    send: Option<bool>,
    show: Option<bool>,
    #[serde(default)]
    ignore_apps: Vec<String>,
    reply: Option<crate::notifications::ReplyMode>,
    dismiss_on_phone: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LanFile {
    port: Option<u16>,
    mdns: Option<bool>,
    enabled: Option<bool>,
}

/// Fully resolved settings.
#[derive(Debug, Clone)]
pub struct Config {
    pub name: String,
    pub device_type: DeviceType,
    pub data_dir: PathBuf,
    pub bus_name: String,
    pub tray: bool,
    pub lan_port: u16,
    pub mdns: bool,
    pub lan: bool,
    pub notifications: crate::notifications::Settings,
    /// Send every copy automatically (otherwise only on request).
    pub clipboard_auto: bool,
    pub share: crate::share::Settings,
    /// The relay for reaching devices over the internet; paired phones learn it from us.
    pub relay: Option<String>,
    /// Pad what we send over the relay to 256-byte steps.
    pub relay_padding: bool,
    pub bluetooth: bool,
    pub pause_media_for_calls: bool,
    pub input_backend: crate::input::BackendChoice,
    /// Paired devices may lock, power off or restart this PC.
    pub power_from_phone: bool,
    /// Paired phones and PCs may view and control this PC's screen (not over Bluetooth).
    pub screen_share: bool,
    /// The folder paired devices may browse, if any.
    pub files: crate::file_share::Sharing,
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let path = file_path(path);
        let file: File = match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => File::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let device_type = match file.device_type.as_deref() {
            None => detect_device_type(),
            Some(s) => match DeviceType::parse(s) {
                Some(t) => t,
                None => bail!("device_type must be desktop, laptop, phone or tablet, not {s:?}"),
            },
        };
        let relay = file
            .relay
            .address
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty());
        if let Some(a) = &relay {
            a.parse::<pairly_transport_relay::Relay>()
                .with_context(|| format!("[relay] address in {}", path.display()))?;
            protect(&path);
        }
        Ok(Self {
            relay,
            relay_padding: file.relay.padding.unwrap_or(true),
            bluetooth: file.bluetooth.enabled.unwrap_or(true),
            pause_media_for_calls: file.telephony.pause_media.unwrap_or(true),
            input_backend: file.input.backend.unwrap_or_default(),
            power_from_phone: file.power.from_phone.unwrap_or(true),
            screen_share: file.screen.share_with_phones.unwrap_or(true),
            files: crate::file_share::Sharing {
                on: file.files.share.unwrap_or(false),
                folder: file.files.folder.as_deref().map_or_else(home, expand_home),
                allow_changes: file.files.allow_changes.unwrap_or(false),
            },
            name: file.name.unwrap_or_else(hostname),
            device_type,
            data_dir: file
                .data_dir
                .unwrap_or_else(|| xdg_dir("XDG_DATA_HOME", ".local/share").join("pairly")),
            bus_name: file
                .bus_name
                .unwrap_or_else(|| pairly_dbus::BUS_NAME.to_owned()),
            tray: file.tray.unwrap_or(true),
            lan_port: file.lan.port.unwrap_or(pairly_transport_lan::DEFAULT_PORT),
            mdns: file.lan.mdns.unwrap_or(true),
            lan: file.lan.enabled.unwrap_or(true),
            clipboard_auto: file.clipboard.auto.unwrap_or(true),
            share: crate::share::Settings {
                download_dir: file
                    .share
                    .download_dir
                    .map(|d| expand_home(&d))
                    .unwrap_or_else(download_dir),
                auto_accept: file.share.auto_accept.unwrap_or(true),
                open_urls: file.share.open_urls.unwrap_or(true),
            },
            notifications: crate::notifications::Settings {
                send: file.notifications.send.unwrap_or(true),
                show: file.notifications.show.unwrap_or(true),
                ignore_apps: file.notifications.ignore_apps,
                reply: file
                    .notifications
                    .reply
                    .unwrap_or(crate::notifications::ReplyMode::Auto),
                dismiss_on_phone: file.notifications.dismiss_on_phone.unwrap_or(true),
            },
        })
    }
}

/// Where the config file is: `path`, or the default.
pub fn file_path(path: Option<&Path>) -> PathBuf {
    path.map_or_else(default_path, Path::to_path_buf)
}

/// Set this PC's name in the config file at `path`, keeping everything else (and the comments)
/// as it is: a top-level `name = …` line is replaced, or one is added at the top.
pub fn save_name(path: &Path, name: &str) -> Result<()> {
    edit(path, None, "name", Some(name.into()))
}

/// Save the relay address (or remove it), keeping the rest of the file as it is.
pub fn save_relay(path: &Path, address: Option<&str>) -> Result<()> {
    edit(path, Some("relay"), "address", address.map(Into::into))
}

/// Save the file sharing settings.
pub fn save_file_sharing(path: &Path, sharing: &crate::file_share::Sharing) -> Result<()> {
    edit(path, Some("files"), "share", Some(sharing.on.into()))?;
    let folder = sharing.folder.to_string_lossy().into_owned();
    edit(path, Some("files"), "folder", Some(folder.into()))?;
    edit(
        path,
        Some("files"),
        "allow_changes",
        Some(sharing.allow_changes.into()),
    )
}

/// Set (or with `None`, remove) `key` at the top of the file or in `[section]`.
fn edit(path: &Path, section: Option<&str>, key: &str, value: Option<toml::Value>) -> Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut out = edited(&text, section, key, value).join("\n");
    out.push('\n');
    // Check it still reads before replacing the file.
    toml::from_str::<File>(&out).context("the new config doesn't parse")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = path.with_extension("toml.new");
    write_private(&tmp, &out).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// The file holds the relay's access token: only for its owner to read.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // Made anew, so the mode applies.
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())
}

/// Close a config file others can read (made by hand, or by an older Pairly) when it holds the
/// relay's access token.
fn protect(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let open = std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0);
    if open && let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        tracing::warn!(file = %path.display(), error = %e, "other users can read the relay's token");
    }
}

fn edited(text: &str, section: Option<&str>, key: &str, value: Option<toml::Value>) -> Vec<String> {
    let line = value.map(|v| format!("{key} = {v}"));
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let is_header = |l: &str| l.trim_start().starts_with('[');
    // The lines of the wanted table: the top (before the first header) or `[section]`.
    let (begin, header) = match section {
        None => (0, None),
        Some(name) => {
            let header = format!("[{name}]");
            match lines.iter().position(|l| l.trim() == header) {
                Some(i) => (i + 1, Some(i)),
                None => {
                    let Some(line) = line else { return lines };
                    if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                        lines.push(String::new());
                    }
                    lines.push(header);
                    lines.push(line);
                    return lines;
                }
            }
        }
    };
    let end = lines[begin..]
        .iter()
        .position(|l| is_header(l))
        .map_or(lines.len(), |i| begin + i);
    let existing = lines[begin..end].iter().position(|l| {
        l.trim_start()
            .strip_prefix(key)
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    });
    match (existing, line) {
        (Some(i), Some(line)) => lines[begin + i] = line,
        (Some(i), None) => {
            lines.remove(begin + i);
        }
        (None, Some(line)) => {
            // After the table's leading comments (at the top: the file's header stays first).
            let at = if header.is_some() {
                // After the section's last line, before the blank line that ends it.
                lines[begin..end]
                    .iter()
                    .rposition(|l| !l.trim().is_empty())
                    .map_or(begin, |i| begin + i + 1)
            } else {
                lines[..end]
                    .iter()
                    .position(|l| !l.trim_start().starts_with('#'))
                    .unwrap_or(end)
            };
            lines.insert(at, line);
        }
        (None, None) => {}
    }
    lines
}

fn default_path() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("pairly/config.toml")
}

fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback)
        })
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn expand_home(path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home().join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// `XDG_DOWNLOAD_DIR` from `user-dirs.dirs`, else `~/Downloads`.
fn download_dir() -> PathBuf {
    let dirs = xdg_dir("XDG_CONFIG_HOME", ".config").join("user-dirs.dirs");
    std::fs::read_to_string(dirs)
        .ok()
        .and_then(|text| parse_download_dir(&text))
        .unwrap_or_else(|| home().join("Downloads"))
}

fn parse_download_dir(user_dirs: &str) -> Option<PathBuf> {
    let line = user_dirs
        .lines()
        .find_map(|l| l.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?;
    let value = line.trim().trim_matches('"');
    let path = match value.strip_prefix("$HOME") {
        Some(rest) => home().join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    // A download dir equal to $HOME means "unset" in xdg-user-dirs.
    (path.is_absolute() && path != home()).then_some(path)
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "Linux".to_owned())
}

fn detect_device_type() -> DeviceType {
    let has_battery = std::fs::read_dir("/sys/class/power_supply")
        .map(|dir| {
            dir.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("BAT"))
        })
        .unwrap_or(false);
    if has_battery {
        DeviceType::Laptop
    } else {
        DeviceType::Desktop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_a_name_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // No file yet: one is made.
        save_name(&path, "Desk \"one\"").unwrap();
        let read = |p: &Path| toml::from_str::<File>(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(read(&path).name.as_deref(), Some("Desk \"one\""));
        // Comments, sections and a `name` inside a section stay; the top-level name changes.
        std::fs::write(
            &path,
            "# header\nname = \"Old\"\n\n[lan]\nport = 1\n# name = \"x\"\n",
        )
        .unwrap();
        save_name(&path, "New").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# header\nname = \"New\"\n"));
        assert!(text.contains("[lan]\nport = 1\n# name = \"x\""));
        // No top-level name yet: added after the header comments, before the sections.
        std::fs::write(&path, "# header\n[lan]\nport = 1\n").unwrap();
        save_name(&path, "Third").unwrap();
        let file = read(&path);
        assert_eq!(file.name.as_deref(), Some("Third"));
        assert_eq!(file.lan.port, Some(1));
    }

    #[test]
    fn a_file_with_the_relay_token_is_only_for_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[relay]\naddress = \"wss://tok@relay.example.com\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        Config::load(Some(&path)).unwrap();
        assert_eq!(mode(&path), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_name(&path, "Desk").unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn the_relay_address_is_saved_in_its_section() {
        let text =
            "name = \"Desk\"\n\n[relay]\npadding = true\n\n[screen]\nshare_with_phones = true\n";
        let set = edited(
            text,
            Some("relay"),
            "address",
            Some("wss://t@r.example.com".into()),
        )
        .join("\n");
        assert!(
            set.contains(
                "[relay]\npadding = true\naddress = \"wss://t@r.example.com\"\n\n[screen]"
            ),
            "{set}"
        );
        let changed = edited(
            &set,
            Some("relay"),
            "address",
            Some("wss://u@r.example.com".into()),
        )
        .join("\n");
        assert!(
            changed.contains("address = \"wss://u@r.example.com\"")
                && !changed.contains("wss://t@")
        );
        let removed = edited(&changed, Some("relay"), "address", None).join("\n");
        assert!(!removed.contains("address"), "{removed}");
        assert!(removed.contains("share_with_phones = true"));

        // No [relay] yet: added at the end.
        let added = edited(
            "name = \"Desk\"",
            Some("relay"),
            "address",
            Some("wss://t@h".into()),
        )
        .join("\n");
        assert_eq!(added, "name = \"Desk\"\n\n[relay]\naddress = \"wss://t@h\"");
        assert_eq!(
            edited("name = \"Desk\"", Some("relay"), "address", None),
            ["name = \"Desk\""]
        );
        assert!(toml::from_str::<File>(&added).is_ok());
    }

    #[test]
    fn reads_the_xdg_download_dir() {
        let home = home();
        let text =
            "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Fetched\"\n";
        assert_eq!(parse_download_dir(text), Some(home.join("Fetched")));
        assert_eq!(
            parse_download_dir("XDG_DOWNLOAD_DIR=\"/data/dl\""),
            Some(PathBuf::from("/data/dl"))
        );
        assert_eq!(parse_download_dir("XDG_DOWNLOAD_DIR=\"$HOME/\""), None);
        assert_eq!(parse_download_dir(""), None);
    }
}

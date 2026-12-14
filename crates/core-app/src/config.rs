//! Where clipd keeps its files: this device's key and the list of paired devices.
//!
//! Folder: `OMNIHAND_HOME` if set, else `%APPDATA%\omnihand` (Windows),
//! `~/Library/Application Support/omnihand` (macOS), `$XDG_CONFIG_HOME/omnihand`
//! or `~/.config/omnihand` (Linux).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use iroh::{EndpointId, SecretKey};

const KEY_FILE: &str = "device.key";
const TRUSTED_FILE: &str = "paired-devices.txt";

/// The config folder (created if missing).
pub fn dir() -> anyhow::Result<PathBuf> {
    let d = if let Some(home) = std::env::var_os("OMNIHAND_HOME") {
        PathBuf::from(home)
    } else if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA").ok_or_else(|| anyhow!("APPDATA is not set"))?)
            .join("omnihand")
    } else {
        let home =
            PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?);
        if cfg!(target_os = "macos") {
            home.join("Library/Application Support/omnihand")
        } else if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
            PathBuf::from(x).join("omnihand")
        } else {
            home.join(".config/omnihand")
        }
    };
    fs::create_dir_all(&d).with_context(|| format!("cannot create {}", d.display()))?;
    // The folder holds the device key: owner only (Unix). On Windows the
    // per-user %APPDATA% already is.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("cannot protect {}", d.display()))?;
    }
    Ok(d)
}

/// This device's key; created on first use. Whoever has this file can act as
/// this device, so it is readable by the owner only (Unix).
pub fn device_key(dir: &Path) -> anyhow::Result<SecretKey> {
    let path = dir.join(KEY_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let bytes = core_crypto::pairing::from_hex(text.trim())
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .ok_or_else(|| anyhow!("{} is damaged", path.display()))?;
            Ok(SecretKey::from_bytes(&bytes))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Two first runs at once (e.g. `clipd devices` while sync starts)
            // must end up with ONE key: create it under the files lock, and
            // only if nobody else did in the meantime.
            let guard = files_lock(dir)?;
            if path.exists() {
                drop(guard);
                return device_key(dir);
            }
            let key = SecretKey::generate();
            let hex = core_crypto::pairing::to_hex(&key.to_bytes());
            write_private(&path, &hex)?;
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Short lock around read-change-write of the config files. Separate from the
/// device [`lock`]: `clipd forget` must work while sync holds that one.
pub(crate) fn files_lock(dir: &Path) -> anyhow::Result<fs::File> {
    let path = dir.join("files.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    file.lock()
        .with_context(|| format!("cannot lock {}", path.display()))?;
    Ok(file)
}

/// Writes a file only the owner can read, via a temp file + rename.
pub(crate) fn write_private(path: &Path, text: &str) -> anyhow::Result<()> {
    // Fresh temp file per process: an old or planted file is never reused, so the
    // owner-only mode always applies.
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp)
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
}

/// A paired device.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub id: EndpointId,
    pub name: String,
}

/// The devices this one is paired with. File format: one `<code> <name>` per
/// line; a pairing that the other device has not confirmed yet is a
/// `pending:<generation> <code> <name>` line.
///
/// `devices` holds the confirmed pairings only. A pending line is never
/// trusted: it does not count in [`Paired::contains`], it blocks a confirmed
/// entry of the same device in [`Paired::trusts`] (a re-pair in flight), and
/// older versions skip it ("pending" is not a device key). Being on disk, it
/// survives a crash: a pairing cut off before its confirmation stays untrusted
/// after a restart (the engine drops such stale lines when it starts).
///
/// The generation tells pairings of the same device apart across a forget: a
/// save that finds no pending line starts a new generation, and a keep or undo
/// acts only on the generation it saved. A forget drops the line, so an
/// attempt that saved before the forget can never touch (promote or drop) the
/// line of an attempt that saved after it. Read from the file, so a
/// `clipd forget` from another process counts too.
#[derive(Debug, Default)]
pub struct Paired {
    pub devices: Vec<Device>,
    /// Pairings not confirmed by the other device yet (at most one per device).
    pub pending: Vec<Pending>,
}

/// A pairing not confirmed by the other device yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub id: EndpointId,
    pub name: String,
    /// Which run of saves of this device the line belongs to (see [`Paired`]).
    pub generation: u64,
}

/// Marks a pairing not confirmed yet in `paired-devices.txt`.
const PENDING: &str = "pending:";

impl Paired {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(TRUSTED_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        Ok(Self::parse(&text))
    }

    /// Lines that do not parse are skipped (never trusted).
    fn parse(text: &str) -> Self {
        fn device(line: &str) -> Option<Device> {
            let (id, name) = line.split_once(' ').unwrap_or((line, ""));
            Some(Device {
                id: id.parse().ok()?,
                name: name.trim().to_owned(),
            })
        }
        let mut list = Self::default();
        for line in text.lines().map(str::trim) {
            match line.strip_prefix(PENDING) {
                Some(rest) => {
                    let (generation, rest) = rest.split_once(' ').unwrap_or((rest, ""));
                    if let (Ok(generation), Some(d)) = (generation.parse(), device(rest.trim())) {
                        list.pending.retain(|p| p.id != d.id);
                        list.pending.push(Pending {
                            id: d.id,
                            name: d.name,
                            generation,
                        });
                    }
                }
                None => {
                    if let Some(d) = device(line) {
                        list.devices.push(d);
                    }
                }
            }
        }
        list
    }

    fn render(&self) -> String {
        let confirmed = self
            .devices
            .iter()
            .map(|d| format!("{} {}\n", d.id, d.name));
        let pending = self
            .pending
            .iter()
            .map(|p| format!("{PENDING}{} {} {}\n", p.generation, p.id, p.name));
        confirmed.chain(pending).collect()
    }

    fn save(&self, dir: &Path) -> anyhow::Result<()> {
        write_private(&dir.join(TRUSTED_FILE), &self.render())
    }

    /// Loads, changes and saves the list as one step, so a pairing and a
    /// `clipd forget` at the same moment cannot undo each other (e.g. bring a
    /// forgotten device back). Not saved if `change` returns `false`.
    pub fn update<T>(dir: &Path, change: impl FnOnce(&mut Self) -> (T, bool)) -> anyhow::Result<T> {
        let _guard = files_lock(dir)?;
        let mut list = Self::load(dir)?;
        let (out, save) = change(&mut list);
        if save {
            list.save(dir)?;
        }
        Ok(out)
    }

    /// Adds or renames a device.
    pub fn add(&mut self, id: EndpointId, name: &str) {
        self.devices.retain(|d| d.id != id);
        self.devices.push(Device {
            id,
            name: name.to_owned(),
        });
    }

    /// Removes devices matching a code or a name (case-insensitive), together
    /// with a pairing of them still pending. Returns how many devices.
    pub fn remove(&mut self, code_or_name: &str) -> usize {
        let matches = |d: &Device| {
            d.id.to_string() == code_or_name || d.name.eq_ignore_ascii_case(code_or_name)
        };
        let mut gone: Vec<EndpointId> = Vec::new();
        let pending = self.pending.iter().map(|p| Device {
            id: p.id,
            name: p.name.clone(),
        });
        for d in self.devices.iter().cloned().chain(pending) {
            if matches(&d) && !gone.contains(&d.id) {
                gone.push(d.id);
            }
        }
        self.devices.retain(|d| !gone.contains(&d.id));
        self.pending.retain(|d| !gone.contains(&d.id));
        gone.len()
    }

    /// Paired and confirmed (a pending pairing does not count).
    pub fn contains(&self, id: &EndpointId) -> bool {
        self.devices.iter().any(|d| &d.id == id)
    }

    /// Trusted for sync: paired, confirmed, and no pairing of it in flight.
    pub fn trusts(&self, id: &EndpointId) -> bool {
        self.contains(id) && !self.is_pending(id)
    }

    /// A pairing of `id` waits for the other device's confirmation.
    pub fn is_pending(&self, id: &EndpointId) -> bool {
        self.pending.iter().any(|d| &d.id == id)
    }

    /// The generation of the pending pairing of `id`, if one is in flight.
    pub fn pending_generation(&self, id: &EndpointId) -> Option<u64> {
        self.pending
            .iter()
            .find(|p| &p.id == id)
            .map(|p| p.generation)
    }

    /// Marks a pairing of `id` as in flight and returns its generation: the
    /// one already pending (renamed to `name`), or `fresh` if none is. A
    /// confirmed entry of it stays as it is until [`Paired::confirm`].
    pub fn set_pending(&mut self, id: EndpointId, name: &str, fresh: u64) -> u64 {
        let generation = self.pending_generation(&id).unwrap_or(fresh);
        self.pending.retain(|p| p.id != id);
        self.pending.push(Pending {
            id,
            name: name.to_owned(),
            generation,
        });
        generation
    }

    /// Makes the pending pairing of `id` of `generation` a confirmed one under
    /// `name`; `false` (nothing changed) if none of that generation is
    /// pending, e.g. it was forgotten meanwhile (and maybe saved again since).
    /// `still_open`: another attempt of the same generation is still in
    /// flight, so the pending mark stays (untrusted until that one ends too).
    pub fn confirm(
        &mut self,
        id: EndpointId,
        name: &str,
        generation: u64,
        still_open: bool,
    ) -> bool {
        if self.pending_generation(&id) != Some(generation) {
            return false;
        }
        self.add(id, name);
        if !still_open {
            self.pending.retain(|p| p.id != id);
        }
        true
    }

    /// Ends the pending pairing of `id` of `generation` (taken back); a
    /// confirmed entry from before stays as it is. `false` if none of that
    /// generation was pending.
    pub fn drop_pending(&mut self, id: &EndpointId, generation: u64) -> bool {
        if self.pending_generation(id) != Some(generation) {
            return false;
        }
        self.pending.retain(|p| &p.id != id);
        true
    }

    pub fn name(&self, id: &EndpointId) -> String {
        self.devices
            .iter()
            .find(|d| &d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| id.to_string())
    }
}

/// This device's name as shown to others: the computer name.
pub fn device_name() -> String {
    gethostname::gethostname()
        .to_string_lossy()
        .trim_end_matches(".local")
        .to_owned()
}

/// Held while this device's engine runs: a second `clipd sync`, `clipd pair` or
/// tray app on the same device would fight over the same device key.
pub struct Lock {
    _file: fs::File,
}

/// Takes the device lock, or fails if another omnihand is running here.
pub fn lock(dir: &Path) -> anyhow::Result<Lock> {
    let path = dir.join("omnihand.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock { _file: file }),
        Err(fs::TryLockError::WouldBlock) => anyhow::bail!(
            "omnihand is already running on this device (clipd sync, clipd pair or the app) - stop it first"
        ),
        Err(fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("cannot lock {}", path.display()))
        }
    }
}

/// Per-device settings (the tray app's checkboxes and the ignore list).
///
/// File `settings.txt`: `passwords=on|off`, then one `ignore=<app id>` line per
/// app the user never wants copies from (Windows exe name or macOS bundle id).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// "Also sync passwords".
    pub passwords: bool,
    /// Apps whose copies are never sent ("Never sync copies from...").
    pub ignore_apps: Vec<String>,
}

/// Cleans a list of app ids: trimmed, empty ids and ids with a control
/// character (a line break would forge a settings line) dropped, duplicates
/// (case-insensitive) dropped, first spelling and order kept.
pub fn clean_app_ids<I, S>(ids: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = id.as_ref().trim();
        if id.is_empty() || id.chars().any(char::is_control) {
            continue;
        }
        if !out.iter().any(|o| o.eq_ignore_ascii_case(id)) {
            out.push(id.to_owned());
        }
    }
    out
}

impl Settings {
    const FILE: &str = "settings.txt";

    /// Reads the settings; missing file or unknown lines = defaults.
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(Self::FILE);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        Ok(Self::parse(&text))
    }

    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        let mut ignore: Vec<&str> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("passwords=") {
                s.passwords = v.trim() == "on";
            } else if let Some(v) = line.strip_prefix("ignore=") {
                ignore.push(v);
            }
        }
        s.ignore_apps = clean_app_ids(ignore);
        s
    }

    fn render(&self) -> String {
        let on = if self.passwords { "on" } else { "off" };
        let mut out = format!(
            "passwords={on}
"
        );
        for id in clean_app_ids(&self.ignore_apps) {
            out.push_str(&format!(
                "ignore={id}
"
            ));
        }
        out
    }

    /// Writes the settings (owner-only file).
    pub fn save(&self, dir: &Path) -> anyhow::Result<()> {
        write_private(&dir.join(Self::FILE), &self.render())
    }

    /// Loads, changes and saves the settings as one step (under the files
    /// lock), so a change of one setting never undoes another one made at the
    /// same moment. Not saved if the file cannot be read.
    pub fn update<T>(dir: &Path, change: impl FnOnce(&mut Self) -> T) -> anyhow::Result<T> {
        let _guard = files_lock(dir)?;
        let mut settings = Self::load(dir)?;
        let out = change(&mut settings);
        settings.save(dir)?;
        Ok(out)
    }
}

/// Whose device a paired device is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    Mine,
    Others,
    Unasked,
}

/// What a paired device may do: whose it is, and its two switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceTrust {
    pub owner: Owner,
    pub auto: bool,
    pub passwords: bool,
}

impl DeviceTrust {
    pub fn mine() -> Self {
        Self {
            owner: Owner::Mine,
            auto: true,
            passwords: true,
        }
    }

    pub fn others() -> Self {
        Self {
            owner: Owner::Others,
            auto: false,
            passwords: false,
        }
    }

    pub fn unasked() -> Self {
        Self {
            owner: Owner::Unasked,
            auto: false,
            passwords: false,
        }
    }
}

/// Per-device trust switches and "forgotten" marks, in `<dir>/trust`. One line
/// per device: `<id> owner=mine|others|unasked auto=0|1 passwords=0|1`, or
/// `<id> forgotten`. A device without a line (an old pairing) is `mine()`; a
/// broken line is never more trusting than it says (see [`Trust::parse`]).
#[derive(Debug, Default)]
pub struct Trust {
    devices: Vec<(EndpointId, DeviceTrust)>,
    forgotten: Vec<EndpointId>,
}

impl Trust {
    const FILE: &'static str = "trust";

    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(Self::FILE);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Self::parse(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Lines without a valid id are skipped. In a device line, a missing or
    /// broken owner reads as `Unasked` and a missing or broken switch as off.
    fn parse(text: &str) -> Self {
        let mut t = Self::default();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let Some(id) = words.next().and_then(|w| w.parse::<EndpointId>().ok()) else {
                continue;
            };
            let rest: Vec<&str> = words.collect();
            if rest == ["forgotten"] {
                t.mark_forgotten(id);
                continue;
            }
            let mut d = DeviceTrust::unasked();
            for w in rest {
                match w.split_once('=') {
                    Some(("owner", "mine")) => d.owner = Owner::Mine,
                    Some(("owner", "others")) => d.owner = Owner::Others,
                    Some(("auto", v)) => d.auto = v == "1",
                    Some(("passwords", v)) => d.passwords = v == "1",
                    _ => {}
                }
            }
            if d.owner == Owner::Unasked {
                // Whatever the switches say, an unanswered device is private.
                d.auto = false;
                d.passwords = false;
            }
            t.set(id, d);
        }
        t
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for (id, d) in &self.devices {
            let owner = match d.owner {
                Owner::Mine => "mine",
                Owner::Others => "others",
                Owner::Unasked => "unasked",
            };
            out.push_str(&format!(
                "{id} owner={owner} auto={} passwords={}\n",
                u8::from(d.auto),
                u8::from(d.passwords)
            ));
        }
        for id in &self.forgotten {
            out.push_str(&format!("{id} forgotten\n"));
        }
        out
    }

    fn save(&self, dir: &Path) -> anyhow::Result<()> {
        write_private(&dir.join(Self::FILE), &self.render())
    }

    /// Loads, changes and saves as one step under the files lock (like
    /// [`Paired::update`]). Not saved if `change` returns `false`.
    pub fn update<T>(dir: &Path, change: impl FnOnce(&mut Self) -> (T, bool)) -> anyhow::Result<T> {
        let _guard = files_lock(dir)?;
        let mut trust = Self::load(dir)?;
        let (out, save) = change(&mut trust);
        if save {
            trust.save(dir)?;
        }
        Ok(out)
    }

    /// A device with no line is an old pairing: `mine()`.
    pub fn get(&self, id: &EndpointId) -> DeviceTrust {
        self.devices
            .iter()
            .find(|(i, _)| i == id)
            .map_or_else(DeviceTrust::mine, |(_, d)| *d)
    }

    pub fn set(&mut self, id: EndpointId, trust: DeviceTrust) {
        self.remove(&id);
        self.devices.push((id, trust));
    }

    pub fn remove(&mut self, id: &EndpointId) {
        self.devices.retain(|(i, _)| i != id);
    }

    pub fn mark_forgotten(&mut self, id: EndpointId) {
        if !self.is_forgotten(&id) {
            self.forgotten.push(id);
        }
    }

    pub fn is_forgotten(&self, id: &EndpointId) -> bool {
        self.forgotten.contains(id)
    }

    pub fn clear_forgotten(&mut self, id: &EndpointId) {
        self.forgotten.retain(|i| i != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_instance_is_refused() {
        let dir = std::env::temp_dir().join(format!("omnihand-lock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let first = lock(&dir).unwrap();
        let err = lock(&dir).err().expect("second lock must fail");
        assert!(format!("{err:#}").contains("already running"), "{err:#}");
        drop(first);
        assert!(lock(&dir).is_ok(), "free again once the first one stopped");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_round_trip_and_defaults() {
        assert_eq!(Settings::parse(""), Settings::default());
        assert!(Settings::parse("passwords=on\n").passwords);
        assert!(!Settings::parse("passwords=yes\njunk\n").passwords);
        let dir = std::env::temp_dir().join(format!("omnihand-set-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(Settings::load(&dir).unwrap(), Settings::default());
        Settings {
            passwords: true,
            ..Settings::default()
        }
        .save(&dir)
        .unwrap();
        assert!(Settings::load(&dir).unwrap().passwords);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Both settings live in one file: saving one must not lose the other.
    #[test]
    fn settings_round_trip_keeps_both() {
        let dir = std::env::temp_dir().join(format!("omnihand-set2-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let both = Settings {
            passwords: true,
            ignore_apps: vec!["notepad++.exe".into(), "com.example.App".into()],
        };
        both.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir).unwrap(), both);
        // A passwords change keeps the list ...
        Settings::update(&dir, |s| s.passwords = false).unwrap();
        let after = Settings::load(&dir).unwrap();
        assert!(!after.passwords);
        assert_eq!(after.ignore_apps, both.ignore_apps);
        // ... and a list change keeps passwords.
        Settings::update(&dir, |s| s.passwords = true).unwrap();
        Settings::update(&dir, |s| s.ignore_apps.push("code.exe".into())).unwrap();
        let after = Settings::load(&dir).unwrap();
        assert!(after.passwords);
        assert_eq!(after.ignore_apps.len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignore_lines_are_cleaned() {
        let s = Settings::parse(
            "ignore= Notepad++.exe 
ignore=notepad++.exe
ignore=
",
        );
        assert_eq!(s.ignore_apps, vec!["Notepad++.exe".to_owned()]);
        assert!(!s.passwords);
        // An id with a line break cannot forge a settings line when saved.
        let forged = Settings {
            passwords: false,
            ignore_apps: vec![
                "a.exe
passwords=on"
                    .into(),
                String::new(),
                "b.exe".into(),
            ],
        };
        assert_eq!(
            Settings::parse(&forged.render()).ignore_apps,
            vec!["b.exe".to_owned()]
        );
        assert!(!Settings::parse(&forged.render()).passwords);
    }

    fn id(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn paired_list_round_trips() {
        let mut p = Paired::default();
        p.add(id(1), "MacBook Pro");
        p.add(id(2), "Windows PC");
        p.add(id(1), "MacBook"); // rename, no duplicate
        let back = Paired::parse(&p.render());
        assert_eq!(back.devices.len(), 2);
        assert!(back.contains(&id(1)));
        assert_eq!(back.name(&id(1)), "MacBook");
        assert!(!back.contains(&id(3)));
    }

    #[test]
    fn broken_lines_are_never_trusted() {
        let p = Paired::parse(&format!(
            "not-a-key Evil\n\n   \npending\npending junk x\npending:x {} y\npending:1 junk\n",
            id(1)
        ));
        assert!(p.devices.is_empty() && p.pending.is_empty());
    }

    /// Sol, 2d.3 review: a pending pairing is never trusted, survives a round
    /// trip (so an unrelated update keeps it), blocks a confirmed entry of the
    /// same device, goes with a forget, and older versions skip its line.
    #[test]
    fn pending_pairings_are_kept_but_never_trusted() {
        let mut p = Paired::default();
        p.add(id(1), "Mac");
        assert_eq!(p.set_pending(id(1), "New Mac", 7), 7); // re-pair in flight
        assert_eq!(p.set_pending(id(2), "Phone", 8), 8); // first pairing in flight
        assert_eq!(p.set_pending(id(2), "Phone", 9), 8, "joins the pending one");
        let mut back = Paired::parse(&p.render());
        assert!(back.contains(&id(1)) && !back.trusts(&id(1)));
        assert_eq!(back.name(&id(1)), "Mac");
        assert!(!back.contains(&id(2)) && !back.trusts(&id(2)));
        assert!(back.is_pending(&id(2)));
        assert_eq!(back.pending_generation(&id(2)), Some(8));
        // What an older version keeps: the lines that start with a key.
        let old: Vec<String> = p
            .render()
            .lines()
            .filter(|l| l.split(' ').next().unwrap().parse::<EndpointId>().is_ok())
            .map(str::to_owned)
            .collect();
        assert_eq!(old, vec![format!("{} Mac", id(1))]);
        assert!(!back.confirm(id(2), "Phone", 9, false), "other generation");
        assert!(!back.drop_pending(&id(2), 9), "other generation");
        assert!(back.confirm(id(2), "Phone", 8, false));
        assert!(back.trusts(&id(2)));
        assert!(
            !back.confirm(id(2), "Phone", 8, false),
            "nothing pending any more"
        );
        assert_eq!(
            back.remove("new mac"),
            1,
            "a forget ends a pending pairing too"
        );
        assert!(!back.contains(&id(1)) && !back.is_pending(&id(1)));
    }

    #[test]
    fn remove_by_name_or_code() {
        let mut p = Paired::default();
        p.add(id(1), "MacBook");
        p.add(id(2), "Phone");
        assert_eq!(p.remove("macbook"), 1);
        assert_eq!(p.remove(&id(2).to_string()), 1);
        assert_eq!(p.remove("nothing"), 0);
    }

    #[test]
    fn concurrent_updates_are_not_lost() {
        let d = std::env::temp_dir().join(format!("omnihand-upd-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let threads: Vec<_> = (1..=8u8)
            .map(|n| {
                let d = d.clone();
                std::thread::spawn(move || {
                    Paired::update(&d, |l| {
                        l.add(id(n), &format!("dev{n}"));
                        ((), true)
                    })
                    .unwrap()
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(Paired::load(&d).unwrap().devices.len(), 8);
        let gone = Paired::update(&d, |l| (l.remove("dev3"), true)).unwrap();
        assert_eq!(gone, 1);
        assert!(!Paired::load(&d).unwrap().contains(&id(3)));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn trust_defaults_to_mine_for_old_pairings() {
        let d = std::env::temp_dir().join(format!("omnihand-trust0-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        assert_eq!(Trust::load(&d).unwrap().get(&id(1)), DeviceTrust::mine());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn trust_round_trips() {
        let d = std::env::temp_dir().join(format!("omnihand-trust1-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let half = DeviceTrust {
            owner: Owner::Mine,
            auto: true,
            passwords: false,
        };
        Trust::update(&d, |t| {
            t.set(id(1), DeviceTrust::others());
            t.set(id(2), half);
            t.set(id(4), DeviceTrust::unasked());
            t.mark_forgotten(id(3));
            ((), true)
        })
        .unwrap();
        let t = Trust::load(&d).unwrap();
        assert_eq!(t.get(&id(1)), DeviceTrust::others());
        assert_eq!(t.get(&id(2)), half);
        assert_eq!(t.get(&id(4)), DeviceTrust::unasked());
        assert!(t.is_forgotten(&id(3)) && !t.is_forgotten(&id(1)));
        Trust::update(&d, |t| {
            t.remove(&id(1));
            t.clear_forgotten(&id(3));
            ((), true)
        })
        .unwrap();
        let t = Trust::load(&d).unwrap();
        assert_eq!(t.get(&id(1)), DeviceTrust::mine(), "no line any more");
        assert!(!t.is_forgotten(&id(3)));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn broken_trust_line_is_not_more_trusting() {
        let t = Trust::parse(&format!(
            "{} owner=others auto=banana\n{} owner=banana auto=1 passwords=1\nnot-a-key owner=mine\n",
            id(1),
            id(2)
        ));
        assert_eq!(t.get(&id(1)), DeviceTrust::others());
        assert_eq!(t.get(&id(2)), DeviceTrust::unasked());
    }

    #[test]
    fn trust_updates_do_not_race() {
        let d = std::env::temp_dir().join(format!("omnihand-trust2-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let threads: Vec<_> = (1..=8u8)
            .map(|n| {
                let d = d.clone();
                std::thread::spawn(move || {
                    Trust::update(&d, |t| {
                        t.set(id(n), DeviceTrust::others());
                        ((), true)
                    })
                    .unwrap()
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let t = Trust::load(&d).unwrap();
        assert!((1..=8u8).all(|n| t.get(&id(n)) == DeviceTrust::others()));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn concurrent_first_runs_share_one_key() {
        let d = std::env::temp_dir().join(format!("omnihand-key2-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let d = d.clone();
                std::thread::spawn(move || device_key(&d).unwrap().public())
            })
            .collect();
        let keys: std::collections::HashSet<_> =
            threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(keys.len(), 1, "every first run must get the same key");
        assert_eq!(
            device_key(&d).unwrap().public(),
            *keys.iter().next().unwrap()
        );
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn device_key_is_created_once_and_reused() {
        let d = std::env::temp_dir().join(format!("omnihand-test-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let k1 = device_key(&d).unwrap();
        let k2 = device_key(&d).unwrap();
        assert_eq!(k1.public(), k2.public());
        fs::write(d.join(KEY_FILE), "garbage").unwrap();
        assert!(
            device_key(&d).is_err(),
            "a damaged key must not be replaced silently"
        );
        fs::remove_dir_all(&d).unwrap();
    }
}

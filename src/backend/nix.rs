// SPDX-License-Identifier: GPL-3.0-only
//
// Vinous: the Nix backend (Phase 5, spec 5.4). Apps come from the Nix index
// that ships with the system (built from the pinned nixpkgs, so search works
// offline and never offers a version the system can't build). Installed Nix
// apps are the `apps` of /etc/nixos/vinous.toml, read as the user and never
// written here. Installing or removing one sends the full new list to the root
// helper (`pkexec vinous-center-helper set-apps`), which writes the file and
// rebuilds; its output (Nix's internal-json log and its own lines) becomes
// progress, the current activity and a log. Everything here runs on a
// background thread, never on the UI thread.

use regex::Regex;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fmt, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, LazyLock, Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use super::{Backend, NIX_CLI_CATEGORY, NIX_SOURCE_ID, Package};
use crate::{
    AppId, AppInfo, AppstreamCache, Operation, OperationKind,
    app_info::AppRelease,
    operation::{CancelToken, OperationUpdate, SystemUpdate},
};

/// The index the system ships (modules/center.nix links /share/vinous).
pub const INDEX_PATH: &str = "/run/current-system/sw/share/vinous/nix-index.json.zst";
/// The Vinous-managed file (spec 5.4).
pub const TOML_PATH: &str = "/etc/nixos/vinous.toml";
/// pkexec matches the polkit action after realpath(), so this link works.
pub const HELPER_PATH: &str = "/run/current-system/sw/bin/vinous-center-helper";
/// NixOS's setuid wrapper.
pub const PKEXEC_PATH: &str = "/run/wrappers/bin/pkexec";
/// Shown as the source of every Nix app ("Installing gimp from Nix (system)").
pub const SOURCE_NAME: &str = "Nix (system)";

/// The build (Nix's internal-json) fills the progress bar up to here; the
/// switch, which reports no progress, sits here until it is done.
const BUILD_SHARE: f64 = 90.0;

// Nix's activity and result types (nix/util/logging.hh, Nix 2.35).
const ACT_UNKNOWN: u64 = 0;
const ACT_COPY_PATH: u64 = 100;
const ACT_COPY_PATHS: u64 = 103;
const ACT_BUILDS: u64 = 104;
const ACT_BUILD: u64 = 105;
const ACT_FETCH_TREE: u64 = 112;
const RES_BUILD_LOG_LINE: u64 = 101;
const RES_PROGRESS: u64 = 105;
const RES_POST_BUILD_LOG_LINE: u64 = 107;
// Nix's verbosity: error 0, warn 1, notice 2, info 3, talkative 4.
const LVL_INFO: u64 = 3;

/// One Nix change at a time from this app, even across backend reloads (the
/// helper refuses a second one anyway; this way the next one waits and reads
/// vinous.toml after the first is done).
static BUSY: Mutex<()> = Mutex::new(());

/// One entry of the index (pkgs/vinous-nix-index, PROGRESS 5.16).
#[derive(Clone, Debug, Deserialize)]
pub struct IndexEntry {
    pub attr: String,
    /// Part of the format; Center shows the attribute (what vinous.toml lists).
    #[allow(dead_code)]
    pub pname: String,
    pub version: String,
    pub description: String,
    pub license: String,
    pub desktop: bool,
}

#[derive(Debug, Deserialize)]
pub struct Index {
    pub nixpkgs: String,
    pub packages: Vec<IndexEntry>,
}

impl Index {
    pub fn from_json(json: &[u8]) -> Result<Self, Box<dyn Error>> {
        Ok(serde_json::from_slice(json)?)
    }

    pub fn from_zstd_file(path: &Path) -> Result<Self, Box<dyn Error>> {
        let file = fs::File::open(path)?;
        let json = zstd::decode_all(file)?;
        Self::from_json(&json)
    }
}

/// The AppInfo of one index entry. The name is the attribute (what
/// vinous.toml lists); packages without a desktop entry get the freedesktop
/// category ConsoleOnly, which search hides unless "Command-line tools" is on.
/// Icons (spec 6): the generic one (no icons here). Looking an icon up by
/// the package name in the icon theme cost up to 0.48 s for the first search
/// of a query (measured, PROGRESS 5.19), for a wrong icon now and then.
pub fn app_info(entry: &IndexEntry) -> AppInfo {
    AppInfo {
        source_id: NIX_SOURCE_ID.to_string(),
        source_name: SOURCE_NAME.to_string(),
        name: entry.attr.clone(),
        summary: entry.description.clone(),
        license_opt: (!entry.license.is_empty()).then(|| entry.license.clone()),
        pkgnames: vec![entry.attr.clone()],
        categories: if entry.desktop {
            Vec::new()
        } else {
            vec![NIX_CLI_CATEGORY.to_string()]
        },
        releases: vec![AppRelease {
            timestamp: None,
            version: entry.version.clone(),
            description: None,
            url: None,
        }],
        ..Default::default()
    }
}

/// The index entries `keep` selects as one cache, keyed by attribute name.
pub fn index_cache(
    index: &Index,
    locale: &str,
    keep: impl Fn(&IndexEntry) -> bool,
) -> AppstreamCache {
    let mut cache = AppstreamCache {
        source_id: NIX_SOURCE_ID.to_string(),
        source_name: SOURCE_NAME.to_string(),
        locale: locale.to_string(),
        ..Default::default()
    };
    for entry in index.packages.iter().filter(|entry| keep(entry)) {
        cache
            .infos
            .insert(AppId::new(&entry.attr), Arc::new(app_info(entry)));
    }
    cache
}

/// The `apps` of vinous.toml. An error (unreadable, unparsable, wrong types,
/// a name the index doesn't have) is a sentence for the user. Read only: the
/// file is the helper's to write.
pub fn read_apps(path: &Path, known: &dyn Fn(&str) -> bool) -> Result<Vec<String>, String> {
    let file = path.display();
    let blocked = "Nix apps can't be installed or removed until it is fixed (by hand).";
    let text = fs::read_to_string(path)
        .map_err(|err| format!("{file} can't be read: {err}. {blocked}"))?;
    let doc: toml::Table = text.parse().map_err(|err: toml::de::Error| {
        let line = err
            .span()
            .map(|span| text[..span.start.min(text.len())].lines().count().max(1));
        match line {
            Some(line) => format!(
                "{file} doesn't parse (line {line}: {}). {blocked}",
                err.message()
            ),
            None => format!("{file} doesn't parse ({}). {blocked}", err.message()),
        }
    })?;
    match doc.get("security-edition") {
        None | Some(toml::Value::Boolean(_)) => {}
        Some(_) => {
            return Err(format!(
                "{file}: security-edition must be true or false. {blocked}"
            ));
        }
    }
    let apps = match doc.get("apps") {
        None => Vec::new(),
        Some(toml::Value::Array(array)) => {
            let mut apps = Vec::with_capacity(array.len());
            for value in array {
                match value {
                    toml::Value::String(name) => apps.push(name.clone()),
                    _ => {
                        return Err(format!(
                            "{file}: apps must be a list of package names. {blocked}"
                        ));
                    }
                }
            }
            apps
        }
        Some(_) => {
            return Err(format!(
                "{file}: apps must be a list of package names. {blocked}"
            ));
        }
    };
    let unknown: Vec<&str> = apps
        .iter()
        .map(String::as_str)
        .filter(|name| !known(name))
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "{file} names {} that the Nix index doesn't have: {}. {blocked}",
            if unknown.len() == 1 {
                "a package"
            } else {
                "packages"
            },
            unknown.join(", ")
        ));
    }
    Ok(apps)
}

/// The whole new list for an install or a removal of `attr`.
pub fn apps_after(
    current: &[String],
    kind: &OperationKind,
    attr: &str,
) -> Result<Vec<String>, String> {
    let mut apps = current.to_vec();
    match kind {
        OperationKind::Install => {
            if !apps.iter().any(|name| name == attr) {
                apps.push(attr.to_string());
            }
        }
        OperationKind::Uninstall { .. } => apps.retain(|name| name != attr),
        _ => return Err("Nix apps can only be installed or removed here.".to_string()),
    }
    Ok(apps)
}

/// The helper's `set-apps` request: one JSON line.
pub fn set_apps_request(apps: &[String]) -> String {
    let mut request = serde_json::json!({ "apps": apps }).to_string();
    request.push('\n');
    request
}

/// What the helper's output means for Vinous Center.
#[derive(Clone, Debug, PartialEq)]
pub enum HelperEvent {
    Update(OperationUpdate),
    /// The switch started: no cancel from here on.
    SwitchStarted,
    /// An action's answer (update-check: `update` or `up-to-date`)
    Answer(serde_json::Value),
    /// The one final line.
    Done {
        ok: bool,
        message: String,
    },
}

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("ANSI regex"));

fn strip_ansi(text: &str) -> String {
    ANSI.replace_all(text, "").into_owned()
}

/// "/nix/store/<hash>-figlet-2.2.5" -> "figlet-2.2.5" (and no ".drv").
fn store_name(path: &str) -> &str {
    let name = path.strip_prefix("/nix/store/").unwrap_or(path);
    let name = match name.split_once('-') {
        Some((hash, rest)) if hash.len() == 32 => rest,
        _ => name,
    };
    name.strip_suffix(".drv").unwrap_or(name)
}

/// Turns the helper's stdout lines into progress, activity and log: Nix's
/// internal-json (the build's counters, downloads by bytes) up to
/// BUILD_SHARE, then the switch, then done.
#[derive(Debug, Default)]
pub struct ProgressParser {
    /// activity id -> Nix activity type
    types: HashMap<u64, u64>,
    /// (done, expected) of the Builds and CopyPaths counters
    builds: (u64, u64),
    copies: (u64, u64),
    /// (done, expected) bytes of each path being copied
    copying: HashMap<u64, (u64, u64)>,
    percent: f64,
    activity: String,
}

impl ProgressParser {
    pub fn new() -> Self {
        Self::default()
    }

    fn log(out: &mut Vec<HelperEvent>, line: &str) {
        out.push(HelperEvent::Update(OperationUpdate::Log(strip_ansi(line))));
    }

    fn set_activity(&mut self, out: &mut Vec<HelperEvent>, activity: String) {
        if activity != self.activity {
            self.activity = activity.clone();
            out.push(HelperEvent::Update(OperationUpdate::Activity(activity)));
        }
    }

    /// Never backwards; small steps are not worth a message.
    fn set_percent(&mut self, out: &mut Vec<HelperEvent>, percent: f64) {
        if percent > self.percent && (percent - self.percent >= 0.5 || percent >= BUILD_SHARE) {
            self.percent = percent;
            out.push(HelperEvent::Update(OperationUpdate::Progress(
                percent as f32,
            )));
        }
    }

    fn build_percent(&self) -> f64 {
        let total = self.builds.1 + self.copies.1;
        if total == 0 {
            return 0.0;
        }
        let partial: f64 = self
            .copying
            .values()
            .filter(|(done, expected)| *expected > 0 && done < expected)
            .map(|(done, expected)| *done as f64 / *expected as f64)
            .sum();
        let done = ((self.builds.0 + self.copies.0) as f64 + partial).min(total as f64);
        done * BUILD_SHARE / total as f64
    }

    pub fn line(&mut self, line: &str) -> Vec<HelperEvent> {
        let mut out = Vec::new();
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            return out;
        }
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(value @ serde_json::Value::Object(_)) => value,
            _ => {
                Self::log(&mut out, line);
                return out;
            }
        };
        let str_of = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or("");
        let u64_of = |key: &str| value.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
        let fields = value
            .get("fields")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let field_str = |i: usize| fields.get(i).and_then(|v| v.as_str()).unwrap_or("");
        let field_u64 = |i: usize| fields.get(i).and_then(|v| v.as_u64()).unwrap_or(0);

        if value.get("vinous").is_some() {
            match str_of("vinous") {
                "log" => Self::log(&mut out, str_of("line")),
                "phase" if str_of("phase") == "switch" => {
                    out.push(HelperEvent::SwitchStarted);
                    self.set_activity(&mut out, "Switching to the new system".to_string());
                    self.set_percent(&mut out, BUILD_SHARE);
                }
                "done" => {
                    let ok = value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    if ok {
                        self.set_percent(&mut out, 100.0);
                    }
                    out.push(HelperEvent::Done {
                        ok,
                        message: str_of("message").to_string(),
                    });
                }
                // update-check's answers, for the Updates page
                "update" | "up-to-date" => out.push(HelperEvent::Answer(value.clone())),
                _ => {}
            }
            return out;
        }

        let id = u64_of("id");
        let level = value
            .get("level")
            .and_then(|v| v.as_u64())
            .unwrap_or(u64::MAX);
        match str_of("action") {
            "msg" => {
                if level <= LVL_INFO {
                    Self::log(&mut out, str_of("msg"));
                }
            }
            "start" => {
                let kind = u64_of("type");
                self.types.insert(id, kind);
                let text = str_of("text");
                if level <= LVL_INFO && !text.is_empty() {
                    Self::log(&mut out, text);
                }
                match kind {
                    ACT_COPY_PATH => {
                        self.copying.insert(id, (0, 0));
                        let name = store_name(field_str(0));
                        let from = field_str(1);
                        let activity = if from.starts_with("http") {
                            format!("Downloading {name}")
                        } else {
                            format!("Copying {name}")
                        };
                        self.set_activity(&mut out, activity);
                    }
                    ACT_BUILD => {
                        let activity = format!("Building {}", store_name(field_str(0)));
                        self.set_activity(&mut out, activity);
                    }
                    ACT_UNKNOWN if text.starts_with("evaluating") => {
                        self.set_activity(&mut out, "Evaluating the system configuration".into());
                    }
                    ACT_FETCH_TREE if !text.is_empty() => {
                        self.set_activity(&mut out, strip_ansi(text));
                    }
                    _ => {}
                }
            }
            "stop" => {
                self.types.remove(&id);
                // the CopyPaths counter counts it from now on
                self.copying.remove(&id);
            }
            "result" => match u64_of("type") {
                RES_BUILD_LOG_LINE | RES_POST_BUILD_LOG_LINE => Self::log(&mut out, field_str(0)),
                RES_PROGRESS => {
                    let counts = (field_u64(0), field_u64(1));
                    match self.types.get(&id) {
                        Some(&ACT_BUILDS) => self.builds = counts,
                        Some(&ACT_COPY_PATHS) => self.copies = counts,
                        Some(&ACT_COPY_PATH) => {
                            self.copying.insert(id, counts);
                        }
                        _ => return out,
                    }
                    let percent = self.build_percent();
                    self.set_percent(&mut out, percent);
                }
                _ => {}
            },
            _ => {}
        }
        out
    }
}

/// Starts the helper for one action with stdin, stdout and stderr piped.
pub trait HelperRunner: fmt::Debug + Send + Sync {
    fn spawn(&self, action: &str) -> io::Result<Child>;
}

/// The real one: `pkexec /run/current-system/sw/bin/vinous-center-helper
/// <action>` (polkit asks for the password; the helper runs as root).
#[derive(Debug)]
pub struct PkexecRunner;

impl HelperRunner for PkexecRunner {
    fn spawn(&self, action: &str) -> io::Result<Child> {
        let pkexec = if Path::new(PKEXEC_PATH).exists() {
            PKEXEC_PATH
        } else {
            "pkexec"
        };
        Command::new(pkexec)
            .arg(HELPER_PATH)
            .arg(action)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    }
}

fn write_line(stdin: &Mutex<Option<ChildStdin>>, text: &str) {
    let mut stdin = stdin.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(stdin) = stdin.as_mut() {
        // A helper that has gone says why on stdout (or not at all).
        let _ = stdin
            .write_all(text.as_bytes())
            .and_then(|()| stdin.flush());
    }
}

/// Runs one helper request to its end: Ok (with the action's answers, if
/// any) only on its `done` with ok=true, else its message. stdin stays open
/// until the helper is done (EOF is not a cancel); a cancel writes `cancel`
/// to it, only before the switch.
pub fn run_helper(
    runner: &dyn HelperRunner,
    action: &str,
    request: &str,
    cancel: &CancelToken,
    on_update: &mut dyn FnMut(OperationUpdate),
) -> Result<Vec<serde_json::Value>, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled; nothing was changed.".to_string());
    }
    let mut child = runner.spawn(action).map_err(|err| {
        format!("Vinous Center could not start vinous-center-helper ({err}); nothing was changed.")
    })?;
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "vinous-center-helper has no output; nothing was changed.".to_string())?;
    // pkexec's own messages (not authorized, ...)
    let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let stderr_thread = child.stderr.take().map(|stderr| {
        let lines = stderr_lines.clone();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut lines = lines.lock().unwrap_or_else(|err| err.into_inner());
                if lines.len() < 20 {
                    lines.push(strip_ansi(&line));
                }
            }
        })
    });

    write_line(&stdin, request);
    on_update(OperationUpdate::Cancellable(true));

    let cancellable = Arc::new(AtomicBool::new(true));
    let finished = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (stdin, cancellable, finished, cancel) = (
            stdin.clone(),
            cancellable.clone(),
            finished.clone(),
            cancel.clone(),
        );
        thread::spawn(move || {
            while !finished.load(Ordering::SeqCst) {
                if cancel.is_cancelled() {
                    if cancellable.load(Ordering::SeqCst) {
                        write_line(&stdin, "cancel\n");
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
        })
    };

    let mut parser = ProgressParser::new();
    let mut done = None;
    let mut answers = Vec::new();
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        for event in parser.line(&String::from_utf8_lossy(&buf)) {
            match event {
                HelperEvent::Update(update) => on_update(update),
                HelperEvent::SwitchStarted => {
                    cancellable.store(false, Ordering::SeqCst);
                    on_update(OperationUpdate::Cancellable(false));
                }
                HelperEvent::Answer(answer) => answers.push(answer),
                HelperEvent::Done { ok, message } => done = Some((ok, message)),
            }
        }
    }

    finished.store(true, Ordering::SeqCst);
    let _ = watcher.join();
    // only now: EOF on stdin is not a cancel, but the helper is done
    stdin.lock().unwrap_or_else(|err| err.into_inner()).take();
    let status = child.wait();
    if let Some(thread) = stderr_thread {
        let _ = thread.join();
    }

    match done {
        Some((true, _)) => Ok(answers),
        Some((false, message)) => Err(message),
        None => {
            let stderr = stderr_lines
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .join("\n");
            let detail = if stderr.is_empty() {
                String::new()
            } else {
                format!("\n\n{stderr}")
            };
            let code = status.ok().and_then(|status| status.code());
            Err(match code {
                // pkexec: the password dialog was dismissed or failed
                Some(126) | Some(127) => format!(
                    "Vinous Center was not authorized to make the change; nothing was changed.{detail}"
                ),
                Some(code) => {
                    format!("vinous-center-helper stopped without a result (exit {code}).{detail}")
                }
                None => format!("vinous-center-helper stopped without a result.{detail}"),
            })
        }
    }
}

/// What vinous.toml looked like when it was last read: its mtime and size
/// (None: no file), and its apps (None: an error).
type TomlStat = Option<(Option<SystemTime>, u64)>;

#[derive(Debug, Default)]
struct TomlSeen {
    stat: TomlStat,
    apps: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct Nix {
    locale: String,
    index_path: PathBuf,
    toml_path: PathBuf,
    runner: Arc<dyn HelperRunner>,
    /// Off (the default): AppInfos only for desktop apps and installed ones;
    /// on: for all of the index (the "Command-line tools" switch).
    cli_tools: bool,
    /// Every attribute of the index, sorted: what `knows()` checks.
    attrs: Vec<Box<str>>,
    caches: Vec<AppstreamCache>,
    blocked: Mutex<Option<String>>,
    seen: Mutex<Option<TomlSeen>>,
}

impl Nix {
    pub fn new(locale: &str) -> Result<Self, Box<dyn Error>> {
        Self::with_paths(
            locale,
            Path::new(INDEX_PATH),
            Path::new(TOML_PATH),
            Arc::new(PkexecRunner),
            super::NIX_CLI_TOOLS.load(Ordering::SeqCst),
        )
    }

    pub fn with_paths(
        locale: &str,
        index_path: &Path,
        toml_path: &Path,
        runner: Arc<dyn HelperRunner>,
        cli_tools: bool,
    ) -> Result<Self, Box<dyn Error>> {
        if !index_path.is_file() {
            return Err(format!("no Nix index at {}", index_path.display()).into());
        }
        Ok(Self {
            locale: locale.to_string(),
            index_path: index_path.to_path_buf(),
            toml_path: toml_path.to_path_buf(),
            runner,
            cli_tools,
            attrs: Vec::new(),
            caches: Vec::new(),
            blocked: Mutex::new(None),
            seen: Mutex::new(None),
        })
    }

    fn knows(&self, attr: &str) -> bool {
        self.attrs
            .binary_search_by(|known| known.as_ref().cmp(attr))
            .is_ok()
    }

    fn toml_stat(&self) -> TomlStat {
        fs::metadata(&self.toml_path)
            .ok()
            .map(|meta| (meta.modified().ok(), meta.len()))
    }

    /// vinous.toml's apps; an error also blocks installs and removals.
    fn read_apps(&self) -> Result<Vec<String>, String> {
        let stat = self.toml_stat();
        let res = read_apps(&self.toml_path, &|name| self.knows(name));
        *self.blocked.lock().unwrap_or_else(|err| err.into_inner()) = res.as_ref().err().cloned();
        *self.seen.lock().unwrap_or_else(|err| err.into_inner()) = Some(TomlSeen {
            stat,
            apps: res.as_ref().ok().cloned(),
        });
        res
    }
}

impl Backend for Nix {
    fn load_caches(&mut self, _refresh: bool) -> Result<(), Box<dyn Error>> {
        let start = Instant::now();
        let index = Index::from_zstd_file(&self.index_path)?;
        let parsed = start.elapsed();
        let mut attrs: Vec<Box<str>> = index
            .packages
            .iter()
            .map(|entry| entry.attr.as_str().into())
            .collect();
        if !attrs.is_sorted() {
            attrs.sort_unstable();
        }
        self.attrs = attrs;
        // installed apps get an AppInfo even when they have no desktop entry
        let installed: HashSet<String> = self.read_apps().unwrap_or_default().into_iter().collect();
        let cli_tools = self.cli_tools;
        self.caches = vec![index_cache(&index, &self.locale, |entry| {
            cli_tools || entry.desktop || installed.contains(&entry.attr)
        })];
        log::info!(
            "nix index (nixpkgs {}): {} packages, {} with an AppInfo (command-line tools {}), parsed in {:?}, cache in {:?}",
            index.nixpkgs,
            index.packages.len(),
            self.caches[0].infos.len(),
            if cli_tools { "on" } else { "off" },
            parsed,
            start.elapsed()
        );
        Ok(())
    }

    fn info_caches(&self) -> &[AppstreamCache] {
        &self.caches
    }

    fn installed(&self) -> Result<Vec<Package>, Box<dyn Error>> {
        let cache = self.caches.first().ok_or("the Nix index is not loaded")?;
        let apps = self.read_apps()?;
        Ok(apps
            .iter()
            .filter_map(|attr| {
                let id = AppId::new(attr);
                let info = cache.infos.get(&id)?.clone();
                Some(Package {
                    icon: cache.icon(&info),
                    version: info.version().to_string(),
                    id,
                    info,
                    extra: HashMap::new(),
                })
            })
            .collect())
    }

    fn updates(&self) -> Result<Vec<Package>, Box<dyn Error>> {
        // Nix apps update with the system (the Updates page, Task 20).
        Ok(Vec::new())
    }

    fn file_packages(&self, _path: &str) -> Result<Vec<Package>, Box<dyn Error>> {
        Ok(Vec::new())
    }

    fn operation(
        &self,
        op: &Operation,
        mut f: Box<dyn FnMut(f32) + 'static>,
    ) -> Result<(), Box<dyn Error>> {
        // Only progress: what the trait's old callers get.
        let progress = Arc::new(Mutex::new(Vec::new()));
        let res = {
            let progress = progress.clone();
            self.operation_with(
                op,
                Box::new(move |update| {
                    if let OperationUpdate::Progress(p) = update {
                        progress
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .push(p);
                    }
                }),
                CancelToken::default(),
            )
        };
        for p in progress
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .drain(..)
        {
            f(p);
        }
        res
    }

    fn operation_with(
        &self,
        op: &Operation,
        mut f: Box<dyn FnMut(OperationUpdate) + Send + 'static>,
        cancel: CancelToken,
    ) -> Result<(), Box<dyn Error>> {
        if let Some((action, request)) = system_request(&op.kind) {
            let _busy = wait_busy(&mut *f);
            f(OperationUpdate::Activity(
                "Waiting for authorization".to_string(),
            ));
            return run_helper(&*self.runner, action, &request, &cancel, &mut *f)
                .map(|_| ())
                .map_err(Into::into);
        }
        let attr = op
            .package_ids
            .first()
            .ok_or("no package to install or remove")?
            .raw()
            .to_string();
        if !self.knows(&attr) {
            return Err(format!("{attr} is not in the Nix index; nothing was changed.").into());
        }
        let _busy = wait_busy(&mut *f);
        let current = self.read_apps()?;
        let apps = apps_after(&current, &op.kind, &attr)?;
        f(OperationUpdate::Activity(
            "Waiting for authorization".to_string(),
        ));
        run_helper(
            &*self.runner,
            "set-apps",
            &set_apps_request(&apps),
            &cancel,
            &mut *f,
        )
        .map(|_| ())
        .map_err(Into::into)
    }

    fn recheck(&self) -> bool {
        let stat = self.toml_stat();
        let before = {
            let seen = self.seen.lock().unwrap_or_else(|err| err.into_inner());
            match seen.as_ref() {
                Some(seen) if seen.stat == stat && stat.is_some() => return false,
                Some(seen) if seen.stat.is_none() && stat.is_none() => return false,
                Some(seen) => seen.apps.clone(),
                None => None,
            }
        };
        let blocked_before = self.blocked();
        let after = self.read_apps().ok();
        before != after || blocked_before != self.blocked()
    }

    fn blocked(&self) -> Option<String> {
        self.blocked
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn system_update_check(&self) -> Result<SystemUpdate, String> {
        // no BUSY: the helper's own lock refuses a check during a change
        let answers = run_helper(
            &*self.runner,
            "update-check",
            "{}\n",
            &CancelToken::default(),
            &mut |_| {},
        )?;
        answers
            .iter()
            .find_map(parse_update_answer)
            .ok_or_else(|| "vinous-update gave no answer.".to_string())
    }
}

/// One Nix change at a time from this app (see BUSY); the activity says
/// when it waits.
fn wait_busy(f: &mut dyn FnMut(OperationUpdate)) -> std::sync::MutexGuard<'static, ()> {
    match BUSY.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(err)) => err.into_inner(),
        Err(TryLockError::WouldBlock) => {
            f(OperationUpdate::Activity(
                "Waiting for the other change to finish".to_string(),
            ));
            BUSY.lock().unwrap_or_else(|err| err.into_inner())
        }
    }
}

/// The helper's action and request for a change to the whole system (the
/// security edition, an update, a rollback); None for an app operation.
pub fn system_request(kind: &OperationKind) -> Option<(&'static str, String)> {
    let (action, request) = match kind {
        OperationKind::SetEdition(on) => ("set-edition", serde_json::json!({ "on": on })),
        OperationKind::SystemUpdate { commit, .. } => {
            ("update-apply", serde_json::json!({ "commit": commit }))
        }
        OperationKind::SystemRollback => ("rollback", serde_json::json!({})),
        _ => return None,
    };
    let mut request = request.to_string();
    request.push('\n');
    Some((action, request))
}

/// update-check's answer line as a SystemUpdate.
fn parse_update_answer(value: &serde_json::Value) -> Option<SystemUpdate> {
    let field = |key: &str| value.get(key)?.as_str().map(str::to_string);
    match value.get("vinous")?.as_str()? {
        "update" => Some(SystemUpdate::Available {
            current: field("current")?,
            version: field("version")?,
            commit: field("commit")?,
            notes: field("notes").unwrap_or_default(),
        }),
        "up-to-date" => Some(SystemUpdate::UpToDate {
            current: field("current")?,
        }),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{backend::BackendName, operation::OperationKind, search::text_search_weight};
    use std::{
        fs,
        process::{Command, Stdio},
        sync::atomic::{AtomicUsize, Ordering},
    };

    const INDEX_JSON: &str = r#"{"nixpkgs":"0123abcd","packages":[
{"attr":"gimp","pname":"gimp","version":"3.0.4","description":"GNU Image Manipulation Program","license":"GPL-3.0-or-later","desktop":true},
{"attr":"gimpPlugins.gmic","pname":"gmic-gimp","version":"3.5.5","description":"GIMP plugin for the G'MIC image processing framework","license":"CECILL-2.1","desktop":false},
{"attr":"hello","pname":"hello","version":"2.12.2","description":"Program that produces a familiar, friendly greeting","license":"GPL-3.0-or-later","desktop":false},
{"attr":"inkscape","pname":"inkscape","version":"1.4.2","description":"Vector graphics editor","license":"GPL-3.0-or-later","desktop":true}
]}"#;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn tmpdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vinous-center-test-{}-{}-{}",
            name,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A fake helper: a bash script run as `bash -c <script> helper <action>`
    /// with $T the test's directory, so the tests need no pkexec or root.
    #[derive(Debug)]
    pub(crate) struct ScriptRunner {
        pub(crate) dir: PathBuf,
        pub(crate) script: String,
    }

    impl HelperRunner for ScriptRunner {
        fn spawn(&self, action: &str) -> io::Result<Child> {
            Command::new("bash")
                .arg("-c")
                .arg(&self.script)
                .arg("vinous-center-helper")
                .arg(action)
                .env("T", &self.dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        }
    }

    pub(crate) fn backend(dir: &Path, toml: Option<&str>, script: &str) -> Nix {
        backend_with(dir, toml, script, true)
    }

    fn backend_with(dir: &Path, toml: Option<&str>, script: &str, cli_tools: bool) -> Nix {
        let index_path = dir.join("nix-index.json.zst");
        fs::write(
            &index_path,
            zstd::encode_all(INDEX_JSON.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let toml_path = dir.join("vinous.toml");
        if let Some(toml) = toml {
            fs::write(&toml_path, toml).unwrap();
        }
        let runner = Arc::new(ScriptRunner {
            dir: dir.to_path_buf(),
            script: script.to_string(),
        });
        let mut nix = Nix::with_paths("en", &index_path, &toml_path, runner, cli_tools).unwrap();
        nix.load_caches(false).unwrap();
        nix
    }

    fn info_of(nix: &Nix, attr: &str) -> Arc<AppInfo> {
        nix.info_caches()[0]
            .infos
            .get(&AppId::new(attr))
            .unwrap_or_else(|| panic!("{attr} not in the cache"))
            .clone()
    }

    fn op(nix: &Nix, kind: OperationKind, attr: &str) -> Operation {
        Operation {
            kind,
            backend_name: BackendName::Nix,
            package_ids: vec![AppId::new(attr)],
            infos: vec![info_of(nix, attr)],
        }
    }

    /// Runs an operation, collecting its updates; `on` may react to each.
    pub(crate) fn run(
        nix: &Nix,
        op: &Operation,
        cancel: CancelToken,
        on: impl Fn(&OperationUpdate, &CancelToken) + Send + 'static,
    ) -> (Result<(), String>, Vec<OperationUpdate>) {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let res = {
            let updates = updates.clone();
            let token = cancel.clone();
            nix.operation_with(
                op,
                Box::new(move |u| {
                    on(&u, &token);
                    updates.lock().unwrap().push(u);
                }),
                cancel,
            )
        };
        let updates = updates.lock().unwrap().clone();
        (res.map_err(|e| e.to_string()), updates)
    }

    pub(crate) fn read(path: PathBuf) -> String {
        fs::read_to_string(&path).unwrap_or_else(|_| format!("<no {}>", path.display()))
    }

    pub(crate) const SPEC_TOML: &str = "# Vinous Center: apps installed for everyone, and the security edition.\n\
# Edit here or in Vinous Center. One nixpkgs name per line; # starts a comment.\n\
security-edition = false\n\napps = [\n  \"gimp\",\n  \"inkscape\",  # for the logo work\n]\n";

    /// The helper's happy path: records its action and request, then Nix's
    /// build, the switch, and done.
    pub(crate) const OK_HELPER: &str = r#"
printf '%s\n' "$1" > "$T/action"
IFS= read -r req
printf '%s\n' "$req" > "$T/request"
echo '{"action":"start","id":1,"level":0,"parent":0,"text":"","type":104}'
echo '{"action":"result","fields":[0,1,0,0],"id":1,"type":105}'
echo '{"action":"start","fields":["/nix/store/27lwb5470fxqwpjrhqm0p66gsv8pnaig-hello-2.12.2.drv","",1,1],"id":2,"level":3,"parent":0,"text":"building '\''/nix/store/27lwb5470fxqwpjrhqm0p66gsv8pnaig-hello-2.12.2.drv'\''","type":105}'
echo '{"action":"result","fields":[1,1,0,0],"id":1,"type":105}'
echo '{"action":"stop","id":2}'
echo '{"vinous":"phase","phase":"switch"}'
echo '{"vinous":"log","line":"activating the configuration..."}'
echo '{"vinous":"done","ok":true,"message":"Done."}'
"#;

    fn names(results: &[(String, i64)]) -> Vec<&str> {
        results.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn search(nix: &Nix, query: &str, cli: bool) -> Vec<(String, i64)> {
        let regex = regex::RegexBuilder::new(&regex::escape(query))
            .case_insensitive(true)
            .build()
            .unwrap();
        let mut results: Vec<(String, i64)> = nix.info_caches()[0]
            .infos
            .values()
            .filter_map(|info| Some((info.name.clone(), text_search_weight(&regex, info, cli)?)))
            .collect();
        results.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        results
    }

    #[test]
    fn search_desktop_only_by_default() {
        let dir = tmpdir("search");
        let nix = backend(&dir, Some(SPEC_TOML), OK_HELPER);
        assert_eq!(nix.info_caches()[0].infos.len(), 4);
        assert_eq!(nix.info_caches()[0].source_id, NIX_SOURCE_ID);
        // "gimp" matches gimp by name and the G'MIC plugin by its
        // description, but the plugin has no desktop entry.
        assert_eq!(names(&search(&nix, "gimp", false)), ["gimp"]);
        assert_eq!(names(&search(&nix, "hello", false)), Vec::<&str>::new());
        assert_eq!(names(&search(&nix, "editor", false)), ["inkscape"]);
        let gimp = info_of(&nix, "gimp");
        assert_eq!(gimp.summary, "GNU Image Manipulation Program");
        assert_eq!(gimp.version(), "3.0.4");
        assert_eq!(gimp.license_opt.as_deref(), Some("GPL-3.0-or-later"));
        assert_eq!(gimp.pkgnames, ["gimp"]);
        assert!(!gimp.categories.iter().any(|c| c == NIX_CLI_CATEGORY));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_switch_includes_cli_tools() {
        let dir = tmpdir("search-cli");
        let nix = backend(&dir, Some(SPEC_TOML), OK_HELPER);
        assert_eq!(
            names(&search(&nix, "gimp", true)),
            ["gimp", "gimpPlugins.gmic"]
        );
        assert_eq!(names(&search(&nix, "hello", true)), ["hello"]);
        assert!(
            info_of(&nix, "hello")
                .categories
                .iter()
                .any(|c| c == NIX_CLI_CATEGORY)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_sends_set_apps_then_rebuild() {
        let dir = tmpdir("install");
        let nix = backend(&dir, Some(SPEC_TOML), OK_HELPER);
        let (res, updates) = run(
            &nix,
            &op(&nix, OperationKind::Install, "hello"),
            CancelToken::default(),
            |_, _| {},
        );
        assert_eq!(res, Ok(()));
        // one set-apps request with the whole new list; the helper rebuilds
        assert_eq!(read(dir.join("action")), "set-apps\n");
        assert_eq!(
            read(dir.join("request")),
            "{\"apps\":[\"gimp\",\"inkscape\",\"hello\"]}\n"
        );
        // the app never writes vinous.toml
        assert_eq!(read(dir.join("vinous.toml")), SPEC_TOML);
        assert!(updates.contains(&OperationUpdate::Cancellable(true)));
        assert!(updates.contains(&OperationUpdate::Cancellable(false)));
        assert!(updates.contains(&OperationUpdate::Log(
            "activating the configuration...".into()
        )));
        assert_eq!(updates.last(), Some(&OperationUpdate::Progress(100.0)));

        // complete only on the helper's done: an output that just ends is
        // a failure
        let dir = tmpdir("install-no-done");
        let script = OK_HELPER.replace(
            "echo '{\"vinous\":\"done\",\"ok\":true,\"message\":\"Done.\"}'",
            "exit 0",
        );
        let nix = backend(&dir, Some(SPEC_TOML), &script);
        let (res, _) = run(
            &nix,
            &op(&nix, OperationKind::Install, "hello"),
            CancelToken::default(),
            |_, _| {},
        );
        assert!(res.is_err(), "{res:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_sends_set_apps_without_the_app() {
        let dir = tmpdir("remove");
        let nix = backend(&dir, Some(SPEC_TOML), OK_HELPER);
        let (res, _) = run(
            &nix,
            &op(&nix, OperationKind::Uninstall { purge_data: false }, "gimp"),
            CancelToken::default(),
            |_, _| {},
        );
        assert_eq!(res, Ok(()));
        assert_eq!(read(dir.join("request")), "{\"apps\":[\"inkscape\"]}\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_parses_internal_json() {
        // Lines as the helper relays them (Nix 2.35's internal-json, captured
        // from `nix build --log-format internal-json`, then its own lines).
        let lines = [
            r#"{"action":"start","id":10,"level":4,"parent":0,"text":"evaluating derivation 'path:/etc/nixos#nixosConfigurations.vinous.config.system.build.toplevel'","type":0}"#,
            r#"{"action":"stop","id":10}"#,
            r#"{"action":"msg","level":3,"msg":"these 2 paths will be fetched (1.2 MiB download, 5.9 MiB unpacked):"}"#,
            r#"{"action":"start","id":1,"level":0,"parent":0,"text":"","type":102}"#,
            r#"{"action":"start","id":2,"level":0,"parent":0,"text":"","type":104}"#,
            r#"{"action":"start","id":3,"level":0,"parent":0,"text":"","type":103}"#,
            r#"{"action":"result","fields":[0,1,0,0],"id":2,"type":105}"#,
            r#"{"action":"result","fields":[0,2,0,0],"id":3,"type":105}"#,
            r#"{"action":"result","fields":[100,6156320],"id":1,"type":106}"#,
            r#"{"action":"start","fields":["/nix/store/h8cq0g9wdd7jsjayphdydhmw324rv92v-figlet-2.2.5","https://cache.nixos.org","local"],"id":4,"level":3,"parent":0,"text":"copying path '/nix/store/h8cq0g9wdd7jsjayphdydhmw324rv92v-figlet-2.2.5' from 'https://cache.nixos.org'","type":100}"#,
            r#"{"action":"result","fields":[3078160,6156320,0,0],"id":4,"type":105}"#,
            r#"{"action":"result","fields":[6156320,6156320,0,0],"id":4,"type":105}"#,
            r#"{"action":"stop","id":4}"#,
            r#"{"action":"result","fields":[1,2,0,0],"id":3,"type":105}"#,
            r#"{"action":"result","fields":[2,2,0,0],"id":3,"type":105}"#,
            r#"{"action":"start","fields":["/nix/store/27lwb5470fxqwpjrhqm0p66gsv8pnaig-nixos-system-vinous-26.11.drv","",1,1],"id":5,"level":3,"parent":0,"text":"building '/nix/store/27lwb5470fxqwpjrhqm0p66gsv8pnaig-nixos-system-vinous-26.11.drv'","type":105}"#,
            r#"{"action":"result","fields":["hello from \u001b[1mbuild\u001b[0m"],"id":5,"type":101}"#,
            r#"{"action":"result","fields":[1,1,0,0],"id":2,"type":105}"#,
            r#"{"action":"stop","id":5}"#,
            r#"{"vinous":"phase","phase":"switch"}"#,
            r#"{"vinous":"log","line":"activating the configuration..."}"#,
            "not json at all",
            r#"{"vinous":"done","ok":true,"message":"Done."}"#,
        ];
        let mut parser = ProgressParser::new();
        let mut events = Vec::new();
        let mut progress = Vec::new();
        for line in lines {
            for event in parser.line(line) {
                if let HelperEvent::Update(OperationUpdate::Progress(p)) = event {
                    progress.push(p);
                }
                events.push(event);
            }
        }
        let has = |e: HelperEvent| events.contains(&e);
        let activity = |s: &str| HelperEvent::Update(OperationUpdate::Activity(s.into()));
        let log = |s: &str| HelperEvent::Update(OperationUpdate::Log(s.into()));
        assert!(has(activity("Evaluating the system configuration")));
        assert!(has(activity("Downloading figlet-2.2.5")));
        assert!(has(activity("Building nixos-system-vinous-26.11")));
        assert!(has(activity("Switching to the new system")));
        assert!(has(log(
            "these 2 paths will be fetched (1.2 MiB download, 5.9 MiB unpacked):"
        )));
        assert!(has(log(
            "copying path '/nix/store/h8cq0g9wdd7jsjayphdydhmw324rv92v-figlet-2.2.5' from 'https://cache.nixos.org'"
        )));
        assert!(has(log("hello from build")));
        assert!(has(log("activating the configuration...")));
        assert!(has(log("not json at all")));
        assert!(has(HelperEvent::SwitchStarted));
        assert_eq!(
            events.last(),
            Some(&HelperEvent::Done {
                ok: true,
                message: "Done.".into()
            })
        );
        // never backwards, half a download counts, the build ends below the
        // switch's share, done is 100
        assert!(progress.windows(2).all(|w| w[0] <= w[1]), "{progress:?}");
        assert!(
            progress.iter().any(|p| *p > 0.0 && *p < 30.0),
            "{progress:?}"
        );
        assert!(
            progress.iter().any(|p| *p >= 60.0 && *p < 90.0),
            "{progress:?}"
        );
        assert!(progress.contains(&90.0), "{progress:?}");
        assert_eq!(progress.last(), Some(&100.0));
        // nothing the user can't use: the narinfo queries etc. are not activities
        let mut quiet = ProgressParser::new();
        assert_eq!(
            quiet.line(r#"{"action":"start","fields":["https://cache.nixos.org/x.narinfo"],"id":7,"level":4,"parent":0,"text":"downloading 'https://cache.nixos.org/x.narinfo'","type":101}"#),
            Vec::new()
        );
    }

    #[test]
    fn helper_failure_surfaces_message() {
        let failed = "The rebuild failed; nothing was changed.\n\nerror: builder for '/nix/store/x-hello.drv' failed";
        let dir = tmpdir("fail");
        let script = format!(
            "IFS= read -r req\necho '{{\"vinous\":\"log\",\"line\":\"error: boom\"}}'\nprintf '%s\\n' {}\nexit 1\n",
            shell_quote(
                &serde_json::json!({"vinous": "done", "ok": false, "message": failed}).to_string()
            ),
        );
        let nix = backend(&dir, Some(SPEC_TOML), &script);
        let (res, updates) = run(
            &nix,
            &op(&nix, OperationKind::Install, "hello"),
            CancelToken::default(),
            |_, _| {},
        );
        assert_eq!(res, Err(failed.to_string()));
        assert!(updates.contains(&OperationUpdate::Log("error: boom".into())));

        // busy: the helper refuses at once
        let dir = tmpdir("busy");
        let busy = "Another change is running; try again when it has finished.";
        let script = format!(
            "IFS= read -r req\nprintf '%s\\n' {}\nexit 2\n",
            shell_quote(
                &serde_json::json!({"vinous": "done", "ok": false, "message": busy}).to_string()
            )
        );
        let nix = backend(&dir, Some(SPEC_TOML), &script);
        let (res, _) = run(
            &nix,
            &op(&nix, OperationKind::Install, "hello"),
            CancelToken::default(),
            |_, _| {},
        );
        assert_eq!(res, Err(busy.to_string()));

        // pkexec refused or dismissed: exit 126, nothing on stdout
        let dir = tmpdir("auth");
        let nix = backend(
            &dir,
            Some(SPEC_TOML),
            "echo 'Error executing command as another user: Not authorized' >&2\nexit 126\n",
        );
        let (res, _) = run(
            &nix,
            &op(&nix, OperationKind::Install, "hello"),
            CancelToken::default(),
            |_, _| {},
        );
        let err = res.unwrap_err();
        assert!(err.contains("not authorized"), "{err}");
        assert!(err.contains("nothing was changed"), "{err}");

        // vinous.toml doesn't parse: refused before the helper runs
        let dir = tmpdir("unparsable");
        let nix = backend(&dir, Some("apps = [\n"), OK_HELPER);
        let (res, _) = run(
            &nix,
            &op(&nix, OperationKind::Install, "hello"),
            CancelToken::default(),
            |_, _| {},
        );
        assert!(res.unwrap_err().contains("vinous.toml"));
        assert!(!dir.join("action").exists(), "the helper ran");
        let _ = fs::remove_dir_all(&dir);
    }

    fn shell_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    #[test]
    fn installed_lists_nix_apps_from_vinous_toml() {
        let dir = tmpdir("installed");
        let nix = backend(&dir, Some(SPEC_TOML), OK_HELPER);
        let installed = nix.installed().unwrap();
        let ids: Vec<&str> = installed.iter().map(|p| p.id.raw()).collect();
        assert_eq!(ids, ["gimp", "inkscape"]);
        assert_eq!(installed[0].version, "3.0.4");
        assert_eq!(installed[0].info.source_id, NIX_SOURCE_ID);
        assert_eq!(nix.blocked(), None);

        // no apps key, an empty list: nothing installed
        fs::write(dir.join("vinous.toml"), "security-edition = false\n").unwrap();
        assert!(nix.installed().unwrap().is_empty());
        assert_eq!(nix.blocked(), None);

        // unparsable: an error, offered no install or remove, file untouched
        let broken = "security-edition = false\napps = [\n  \"gimp\"\n  \"inkscape\",\n]\n";
        fs::write(dir.join("vinous.toml"), broken).unwrap();
        assert!(nix.installed().is_err());
        let blocked = nix.blocked().expect("blocked");
        assert!(blocked.contains("vinous.toml"), "{blocked}");
        assert_eq!(read(dir.join("vinous.toml")), broken);

        // a name the index doesn't have
        fs::write(
            dir.join("vinous.toml"),
            "apps = [\"gimp\", \"no-such-app\"]\n",
        )
        .unwrap();
        assert!(nix.installed().is_err());
        assert!(nix.blocked().unwrap().contains("no-such-app"));

        // wrong types
        fs::write(dir.join("vinous.toml"), "apps = \"gimp\"\n").unwrap();
        assert!(nix.installed().is_err());
        assert!(nix.blocked().is_some());

        // fixed by hand: offered again
        fs::write(dir.join("vinous.toml"), SPEC_TOML).unwrap();
        assert_eq!(nix.installed().unwrap().len(), 2);
        assert_eq!(nix.blocked(), None);

        // no file at all
        fs::remove_file(dir.join("vinous.toml")).unwrap();
        assert!(nix.installed().is_err());
        assert!(nix.blocked().unwrap().contains("vinous.toml"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_sends_cancel_line_before_switch() {
        // Before the switch: Cancel writes "cancel" to the helper's stdin
        // (the user's app cannot signal the root helper).
        let dir = tmpdir("cancel");
        let script = r#"
IFS= read -r req
echo '{"action":"start","fields":["/nix/store/27lwb5470fxqwpjrhqm0p66gsv8pnaig-hello-2.12.2.drv","",1,1],"id":2,"level":3,"parent":0,"text":"building","type":105}'
IFS= read -r -t 10 line
printf '%s\n' "$line" > "$T/stdin"
echo '{"vinous":"done","ok":false,"message":"Cancelled; nothing was changed."}'
"#;
        let nix = backend(&dir, Some(SPEC_TOML), script);
        let (res, _) = run(
            &nix,
            &op(&nix, OperationKind::Install, "hello"),
            CancelToken::default(),
            |u, token| {
                if matches!(u, OperationUpdate::Activity(a) if a.starts_with("Building")) {
                    token.cancel();
                }
            },
        );
        assert_eq!(read(dir.join("stdin")), "cancel\n");
        assert_eq!(res, Err("Cancelled; nothing was changed.".to_string()));

        // After the switch started: no cancel is offered or sent; stdin stays
        // open (EOF is not a cancel) and the helper's result stands.
        let dir = tmpdir("cancel-switch");
        let script = r#"
IFS= read -r req
echo '{"vinous":"phase","phase":"switch"}'
IFS= read -r -t 2 line
printf '%s:%s\n' "$?" "$line" > "$T/stdin"
echo '{"vinous":"done","ok":true,"message":"Done."}'
"#;
        let nix = backend(&dir, Some(SPEC_TOML), script);
        let (res, updates) = run(
            &nix,
            &op(&nix, OperationKind::Install, "hello"),
            CancelToken::default(),
            |u, token| {
                if *u == OperationUpdate::Cancellable(false) {
                    token.cancel();
                }
            },
        );
        assert_eq!(res, Ok(()));
        let stdin = read(dir.join("stdin"));
        let status: u32 = stdin.split(':').next().unwrap().parse().unwrap();
        assert!(status > 128, "read did not time out: {stdin:?}");
        assert_eq!(
            updates
                .iter()
                .filter(|u| matches!(u, OperationUpdate::Cancellable(_)))
                .collect::<Vec<_>>(),
            [
                &OperationUpdate::Cancellable(true),
                &OperationUpdate::Cancellable(false)
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn cached(nix: &Nix) -> Vec<String> {
        let mut attrs: Vec<String> = nix.info_caches()[0]
            .infos
            .keys()
            .map(|id| id.raw().to_string())
            .collect();
        attrs.sort();
        attrs
    }

    #[test]
    fn default_load_materialises_desktop_and_installed_only() {
        // The switch off (the default): AppInfos only for desktop apps and
        // what vinous.toml installs; every name is still known.
        let dir = tmpdir("lean");
        let toml = "apps = [\"gimp\", \"hello\"]\n";
        let nix = backend_with(&dir, Some(toml), OK_HELPER, false);
        assert_eq!(cached(&nix), ["gimp", "hello", "inkscape"]);
        let installed = nix.installed().unwrap();
        let ids: Vec<&str> = installed.iter().map(|p| p.id.raw()).collect();
        assert_eq!(ids, ["gimp", "hello"]);
        assert_eq!(
            installed[1].info.summary,
            "Program that produces a familiar, friendly greeting"
        );
        // a CLI tool without an AppInfo can still be installed
        let op = Operation {
            kind: OperationKind::Install,
            backend_name: BackendName::Nix,
            package_ids: vec![AppId::new("gimpPlugins.gmic")],
            infos: vec![Arc::new(AppInfo::default())],
        };
        let (res, _) = run(&nix, &op, CancelToken::default(), |_, _| {});
        assert_eq!(res, Ok(()));
        assert_eq!(
            read(dir.join("request")),
            "{\"apps\":[\"gimp\",\"hello\",\"gimpPlugins.gmic\"]}\n"
        );
        // the switch on: all of them
        let dir = tmpdir("lean-cli");
        let nix = backend_with(&dir, Some(toml), OK_HELPER, true);
        assert_eq!(
            cached(&nix),
            ["gimp", "gimpPlugins.gmic", "hello", "inkscape"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocked_follows_a_hand_edit() {
        // While Center is open, a hand edit of vinous.toml is noticed by a
        // cheap re-check (the app runs it when a Nix app page, Installed or
        // search opens), without installed() running.
        let dir = tmpdir("recheck");
        let nix = backend_with(&dir, Some(SPEC_TOML), OK_HELPER, false);
        assert_eq!(nix.blocked(), None);
        assert!(!nix.recheck(), "nothing changed since the load");
        fs::write(dir.join("vinous.toml"), "apps = [\n").unwrap();
        assert!(nix.recheck());
        assert!(nix.blocked().unwrap().contains("doesn't parse"));
        assert!(!nix.recheck(), "unchanged file: no work");
        fs::write(dir.join("vinous.toml"), "apps = [\"gimp\", \"hello\"]\n").unwrap();
        assert!(nix.recheck());
        assert_eq!(nix.blocked(), None);
        // hello is installed now but has no AppInfo yet: a change the app
        // answers by reloading the backend
        fs::remove_file(dir.join("vinous.toml")).unwrap();
        assert!(nix.recheck());
        assert!(nix.blocked().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_is_one_json_line() {
        assert_eq!(
            set_apps_request(&["gimp".into(), "python313Packages.requests".into()]),
            "{\"apps\":[\"gimp\",\"python313Packages.requests\"]}\n"
        );
        assert_eq!(set_apps_request(&[]), "{\"apps\":[]}\n");
    }

    #[test]
    fn index_parses_the_shipped_format() {
        let index = Index::from_json(INDEX_JSON.as_bytes()).unwrap();
        assert_eq!(index.nixpkgs, "0123abcd");
        assert_eq!(index.packages.len(), 4);
        assert!(index.packages[0].desktop);
        assert!(Index::from_json(b"{\"packages\":[]}").is_err());
    }
}

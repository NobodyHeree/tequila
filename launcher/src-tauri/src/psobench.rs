//! Shader compatibility test of PC Setup. `psobench` compiles shader sources and asks the graphics driver to build
//! each Direct3D 12 pipeline in a process of its own, so that a driver which crashes or hangs is seen, not suffered.
//! This runs it over the launcher's shaders and reads its report.
//!
//! `psobench.exe` lies beside the launcher, with the compiler it loads (`dxcompiler.dll`, `dxil.dll`) and the
//! shader sources in `psobench-shaders`: a release ships all of it (scripts/build-release.ps1), since it has
//! the sources nowhere else. Both steps run without a console window, in a folder of the
//! user's that can always be written to (`workplace`), which is emptied of the last test first:
//!
//! ```text
//! psobench import <the launcher's folder>\psobench-shaders psobench-corpus
//! psobench run psobench-corpus
//! ```
//!
//! The second leaves `psobench-out\rapport.json`, which is what the page is told of. A diagnostic stands for the
//! shaders of one build on one driver: it names both, and the page keeps it for as long as both are the same
//! (`psobench_context`).

use std::{
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, async_runtime};

use crate::{Launcher, Reply, native, process::command, reply};

const EXE: &str = "psobench.exe";
/// What a release ships beside the launcher for this test, and the updater brings along (updater.rs): the tool, and
/// the compiler it loads from its own folder.
pub const SHIPPED: [&str; 3] = [EXE, "dxcompiler.dll", "dxil.dll"];
/// The folder of a release that holds the shader sources: HLSL, and what HLSL includes.
pub const SOURCES: &str = "psobench-shaders";
/// How many folders deep a release's sources lie at most (`replace\raw`, and one to spare).
pub const SOURCES_DEPTH: usize = 3;
/// The sources as the command was first written: a folder of this name is read too, if it holds HLSL.
const SOURCE: &str = "shader-replace";
/// Where the import step writes one file per entry point, and what the run step tests.
const CORPUS: &str = "psobench-corpus";
/// Where the run step leaves its report, below the folder psobench runs in.
const OUTPUT: &str = "psobench-out";
const REPORT: &str = "rapport.json";
/// How deep below the source folder a shader may lie.
const DEPTH: usize = 6;
/// The build this launcher is of: a commit and a time in a release, the version in a build made by hand.
const BUILD: &str = env!("TEQUILA_BUILD_ID");

fn plain(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// Whether `name` is a file of a release's shader sources. (A list of what is let in, as the updater keeps them.)
pub fn source_file(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, kind)| matches!(kind, "hlsl" | "hlsli" | "h") && stem.split('.').all(plain))
}

/// Whether `name` is a folder of them.
pub fn source_folder(name: &str) -> bool {
    plain(name)
}
/// The event that tells the page how far a step is.
const EVENT: &str = "psobench-progress";

/// Where the tool lies on the PC it is developed on. (A release names nobody's folder.)
#[cfg(debug_assertions)]
const DEV_EXE: &str = r"C:\Users\Eliott\Desktop\AMD Shaders\psobench\psobench.exe";

/// `rapport.json`, as far as it is read.
#[derive(Deserialize)]
struct Report {
    #[serde(default)]
    adapter: String,
    #[serde(default)]
    driver: Option<String>,
    #[serde(default)]
    shader_model: String,
    #[serde(default)]
    results: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    name: String,
    #[serde(default)]
    kind: String,
    /// `ok`, `refused`, `lost`, `crashed`, `hung`, `setup` or `skipped`.
    status: String,
    #[serde(default)]
    ms: Option<f64>,
    /// What psobench says of it in one line. Of a crash or a hang this is all it says: the module at fault, the time
    /// waited for.
    #[serde(default)]
    detail: String,
    /// The whole of it, where there is more than that line.
    #[serde(default)]
    message: Option<String>,
}

/// A pipeline the driver did not build.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    name: String,
    kind: String,
    status: String,
    ms: Option<f64>,
    /// The first line of what psobench says of it.
    message: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostic {
    /// The build whose shaders were tested: this one.
    build: &'static str,
    adapter: String,
    driver: Option<String>,
    /// As it is written: `6.6`.
    shader_model: String,
    /// Pipelines that went to the card: all but those set aside beforehand.
    total: usize,
    validated: usize,
    failed: usize,
    /// Set aside before the card (HLSL that psobench cannot prepare): neither validated nor failed.
    skipped: usize,
    failures: Vec<Failure>,
}

fn summarize(report: Report) -> Diagnostic {
    let count = |status: &str| report.results.iter().filter(|row| row.status == status).count();
    let (validated, skipped) = (count("ok"), count("skipped"));
    // (A status this does not know is no success.)
    let failures: Vec<Failure> = report
        .results
        .into_iter()
        .filter(|row| !matches!(row.status.as_str(), "ok" | "skipped"))
        .map(|row| Failure {
            message: row.message.as_deref().and_then(first_line).or_else(|| first_line(&row.detail)),
            name: row.name,
            kind: row.kind,
            status: row.status,
            ms: row.ms,
        })
        .collect();
    Diagnostic {
        build: BUILD,
        adapter: report.adapter,
        driver: report.driver,
        shader_model: report.shader_model.replace('_', "."),
        total: validated + failures.len(),
        validated,
        failed: failures.len(),
        skipped,
        failures,
    }
}

fn first_line(text: &str) -> Option<String> {
    text.lines().map(str::trim).find(|line| !line.is_empty()).map(str::to_owned)
}

/// How far a step is.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    /// `import` reads the sources, `run` builds the pipelines.
    step: &'static str,
    done: usize,
    total: Option<usize>,
}

/// `  100 fichiers lus sur 210`: how far the import step says it is.
fn import_progress(line: &str) -> Option<Progress> {
    let mut words = line.split_whitespace();
    let done = words.next()?.parse().ok()?;
    if [words.next()?, words.next()?, words.next()?] != ["fichiers", "lus", "sur"] {
        return None;
    }
    Some(Progress { step: "import", done, total: words.next()?.parse().ok() })
}

/// The table the run step prints, one line per pipeline once the driver has answered.
#[derive(Default)]
struct Table {
    total: Option<usize>,
    rows: bool,
    done: usize,
}

impl Table {
    /// Reads one line of the run step. Whether the count has changed.
    fn line(&mut self, line: &str) -> bool {
        let text = line.trim();
        if self.rows {
            // (An empty line ends the table, before the summary.)
            self.rows = !text.is_empty();
            self.done += usize::from(self.rows);
            return self.rows;
        }
        if text.starts_with("Dossier") {
            // `Dossier : psobench-corpus (210 pipeline(s), Shader Model 6.6)`
            let count = text.split(" pipeline(s)").next().and_then(|head| head.rsplit('(').next());
            self.total = count.and_then(|count| count.parse().ok());
        } else if self.done == 0 && text.starts_with("pipeline") {
            self.rows = true;
        }
        false
    }

    fn progress(&self) -> Progress {
        Progress { step: "run", done: self.done, total: self.total }
    }
}

/// The psobench at work: closing the launcher ends it.
static CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// Ends the psobench at work, if there is one, and with it the process it has the driver build a pipeline in: left
/// alone, that one would have nobody to end it when the driver hangs.
pub fn stop() {
    if let Some(mut child) = CHILD.lock().unwrap().take() {
        let _ = command("taskkill.exe")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

struct Finished {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs one step of psobench in `dir` to its end, without a window. `seen` gets each line as it is printed.
fn step(exe: &Path, dir: &Path, args: &[&OsStr], mut seen: impl FnMut(&str)) -> Result<Finished> {
    let mut child = command(exe)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Starting {}", exe.display()))?;
    let (out, mut err) = (child.stdout.take(), child.stderr.take());
    *CHILD.lock().unwrap() = Some(child);
    // Read apart, so that neither pipe fills while the other is waited for.
    let errors = thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(err) = &mut err {
            let _ = err.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let mut stdout = String::new();
    if let Some(out) = out {
        let mut reader = BufReader::new(out);
        let mut bytes = Vec::new();
        while reader.read_until(b'\n', &mut bytes).is_ok_and(|read| read > 0) {
            let line = String::from_utf8_lossy(&bytes);
            let line = line.trim_end_matches(['\r', '\n']);
            seen(line);
            stdout.push_str(line);
            stdout.push('\n');
            bytes.clear();
        }
    }
    let stderr = errors.join().unwrap_or_default();
    let Some(mut child) = CHILD.lock().unwrap().take() else {
        bail!("The shader test was stopped.");
    };
    let status = child.wait().context("Waiting for psobench")?;
    Ok(Finished { code: status.code(), stdout, stderr })
}

/// What psobench says went wrong: its error, or else the end of what it printed.
fn said(done: &Finished) -> String {
    let error = done.stderr.trim();
    if !error.is_empty() {
        return error.strip_prefix("psobench : ").unwrap_or(error).to_owned();
    }
    let lines: Vec<&str> = done.stdout.lines().filter(|line| !line.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(6)..].join("\n")
}

fn has_hlsl(folder: &Path, depth: usize) -> bool {
    let Ok(entries) = fs::read_dir(folder) else {
        return false;
    };
    let mut below = Vec::new();
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            below.push(path);
        } else if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("hlsl")) {
            return true;
        }
    }
    depth > 0 && below.iter().any(|folder| has_hlsl(folder, depth - 1))
}

/// The folder the import step reads, of those in `tried`: the first that holds HLSL. psobench compiles sources, so
/// a folder with nothing but the compiled `.dxil` of a release is passed over. Where none does, the first is the
/// one that is missed: a release's own.
fn pick_source(tried: &[PathBuf]) -> Result<&PathBuf> {
    if let Some(found) = tried.iter().find(|folder| has_hlsl(folder, DEPTH)) {
        return Ok(found);
    }
    let first = tried.first().context("No folder to read the shader sources from")?;
    if first.is_dir() {
        bail!("{} holds no .hlsl shader source.", first.display());
    }
    bail!("The shader sources were not found: {} is missing.", first.display())
}

/// Where the import step may read, in `tool` (psobench's folder) and then beside the launcher: the sources a release
/// ships, or a `shader-replace` of sources.
fn sources(tool: &Path) -> Vec<PathBuf> {
    let launcher = std::env::current_exe().ok();
    let beside = launcher.as_deref().and_then(Path::parent).filter(|beside| *beside != tool);
    let tried = [Some(tool), beside].into_iter().flatten().flat_map(|folder| [folder.join(SOURCES), folder.join(SOURCE)]);
    // (A release names nobody's checkout.)
    #[cfg(debug_assertions)]
    let tried = tried.chain(Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).map(|checkout| checkout.join("shaders")));
    tried.collect()
}

fn locate() -> Result<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
        .context("The launcher's own folder could not be located")?
        .join(EXE);
    if beside.is_file() {
        return Ok(beside);
    }
    #[cfg(debug_assertions)]
    if Path::new(DEV_EXE).is_file() {
        return Ok(PathBuf::from(DEV_EXE));
    }
    bail!("psobench.exe was not found beside the launcher ({}).", beside.display())
}

/// Where psobench works: the folder `psobench-corpus` and `psobench-out` are written in. One of the user's own that
/// can always be written to, since the launcher's may not be: the launcher's local data, or else Windows' temporary
/// files.
fn workplace(app: &AppHandle) -> Result<PathBuf> {
    let local = app.path().app_local_data_dir().ok().map(|data| data.join("psobench"));
    first_writable([local, Some(std::env::temp_dir().join("tequila-psobench"))])
}

/// The first of `tried` that takes a file, made if it is not there: a folder that exists may still refuse one.
fn first_writable(tried: impl IntoIterator<Item = Option<PathBuf>>) -> Result<PathBuf> {
    tried
        .into_iter()
        .flatten()
        .find(|folder| fs::create_dir_all(folder).is_ok() && tempfile::tempfile_in(folder).is_ok())
        .context("No folder to test the shaders in could be made")
}

/// Takes away what an earlier test left in `work`: psobench imports into an empty folder only, and neither a shader
/// nor a report of then is one of now.
fn clear(work: &Path) -> Result<()> {
    for left in [CORPUS, OUTPUT].map(|name| work.join(name)) {
        match fs::remove_dir_all(&left) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("Clearing {}", left.display()));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Imports the shaders of `source` and tests them, both in `work`, and reads the report. Every path is an argument
/// of its own, never part of a command line: one with spaces in it stays whole.
fn diagnose(exe: &Path, source: &Path, work: &Path, emit: &dyn Fn(Progress)) -> Result<Diagnostic> {
    clear(work)?;

    emit(Progress { step: "import", done: 0, total: None });
    let import = step(exe, work, &[OsStr::new("import"), source.as_os_str(), OsStr::new(CORPUS)], |line| {
        if let Some(progress) = import_progress(line) {
            emit(progress);
        }
    })?;
    ensure!(import.code == Some(0), "psobench could not import the shaders: {}", said(&import));

    let mut table = Table::default();
    emit(table.progress());
    let test = step(exe, work, &[OsStr::new("run"), OsStr::new(CORPUS)], |line| {
        if table.line(line) {
            emit(table.progress());
        }
    })?;
    // 0: every pipeline was answered for. 1: on one at least the driver crashed, hung or lost the card, and the
    // report says which. Anything else: there is no report of this run.
    ensure!(matches!(test.code, Some(0 | 1)), "psobench could not test the shaders: {}", said(&test));

    let path = work.join(OUTPUT).join(REPORT);
    let reading = || format!("Reading {}", path.display());
    let report: Report =
        serde_json::from_slice(&fs::read(&path).with_context(reading)?).with_context(reading)?;
    Ok(summarize(report))
}

/// One test at a time: both would write the same folders.
static RUNNING: AtomicBool = AtomicBool::new(false);

struct Running;

impl Running {
    fn begin() -> Result<Self> {
        ensure!(!RUNNING.swap(true, Ordering::SeqCst), "The shader test is already running.");
        Ok(Self)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// A graphics card of this PC and the version of its driver, both as psobench writes them of the card it tested
/// (`adapter`, `driver`).
#[derive(Debug, Serialize)]
pub struct Card {
    adapter: String,
    driver: String,
}

/// What a diagnostic the page has kept is held against: it stands while the build and the card's driver are these.
#[derive(Serialize)]
pub struct Present {
    build: &'static str,
    cards: Vec<Card>,
}

#[cfg(windows)]
fn cards() -> Vec<Card> {
    use windows::{
        Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIDevice, IDXGIFactory1},
        core::Interface,
    };
    // SAFETY: plain DXGI calls; every interface is held by its Rust object.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return Vec::new();
        };
        (0..)
            .map_while(|index| factory.EnumAdapters1(index).ok())
            .filter_map(|adapter| {
                let desc = adapter.GetDesc1().ok()?;
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    return None;
                }
                // The driver's user-mode version, as Windows shows it: four numbers of sixteen bits.
                let version = adapter.CheckInterfaceSupport(&IDXGIDevice::IID).ok()? as u64;
                let end = desc.Description.iter().position(|&unit| unit == 0).unwrap_or(desc.Description.len());
                Some(Card {
                    adapter: String::from_utf16_lossy(&desc.Description[..end]).trim().to_owned(),
                    driver: format!("{}.{}.{}.{}", version >> 48, (version >> 32) & 0xffff, (version >> 16) & 0xffff, version & 0xffff),
                })
            })
            .collect()
    }
}

#[cfg(not(windows))]
fn cards() -> Vec<Card> {
    Vec::new()
}

/// The build and the drivers of now, for the page to hold a kept diagnostic against.
#[tauri::command(async)]
pub fn psobench_context() -> Present {
    Present { build: BUILD, cards: cards() }
}

/// Opens the folder the last test left its report in (`psobench-out`), with what psobench kept of each pipeline.
#[tauri::command]
pub fn open_psobench_report(app: AppHandle) -> Reply<()> {
    reply((|| {
        let report = workplace(&app)?.join(OUTPUT);
        ensure!(report.is_dir(), "There is no report yet: {} is missing.", report.display());
        let explorer =
            std::env::var_os("WINDIR").map(PathBuf::from).context("The Windows folder could not be located")?.join("explorer.exe");
        command(explorer).arg(report).spawn().context("Opening the report folder")?;
        Ok(())
    })())
}

/// Tests whether the graphics driver builds the launcher's shaders. Takes minutes: `psobench-progress` says how far
/// it is.
#[tauri::command]
pub async fn run_psobench_diagnostic(app: AppHandle, state: State<'_, Launcher>) -> Reply<Diagnostic> {
    // (The game has the driver compile too.)
    if state.runner.busy() {
        return Err("Stop TEQUILA before testing shader compatibility".into());
    }
    async_runtime::spawn_blocking(move || {
        reply((|| {
            ensure!(!native::running(), native::RUNNING);
            let _running = Running::begin()?;
            let exe = locate()?;
            let tried = sources(exe.parent().context("psobench.exe has no folder")?);
            diagnose(&exe, pick_source(&tried)?, &workplace(&app)?, &|progress| {
                let _ = app.emit(EVENT, progress);
            })
        })())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test at a time of those that start a program: there is one psobench at work (`CHILD`), not one per test.
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn report(statuses: &[&str]) -> Report {
        let rows: Vec<String> = statuses
            .iter()
            .enumerate()
            .map(|(index, status)| {
                format!(
                    r#"{{"name":"p{index}","kind":"calcul","status":"{status}","signature":"{status}","ms":1.5,"detail":"","message":"\n  first\nsecond","job":null}}"#
                )
            })
            .collect();
        let text = format!(
            r#"{{"tool":"psobench","adapter":"AMD Radeon RX 7900 XTX","driver":"32.0.32031.5009","shader_model":"6_6","results":[{}]}}"#,
            rows.join(",")
        );
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn what_was_set_aside_is_neither_validated_nor_failed() {
        let all = summarize(report(&["ok", "ok", "skipped", "ok"]));
        assert_eq!((all.validated, all.total, all.failed, all.skipped), (3, 3, 0, 1));
        assert_eq!((all.adapter.as_str(), all.shader_model.as_str()), ("AMD Radeon RX 7900 XTX", "6.6"));
        assert_eq!(all.driver.as_deref(), Some("32.0.32031.5009"));
        assert!(all.failures.is_empty());
    }

    #[test]
    fn everything_else_the_driver_did_not_build_is_a_failure() {
        let statuses = ["ok", "refused", "lost", "crashed", "hung", "setup", "skipped", "new"];
        let some = summarize(report(&statuses));
        assert_eq!((some.validated, some.total, some.failed, some.skipped), (1, 7, 6, 1));
        let failed: Vec<&str> = some.failures.iter().map(|f| f.status.as_str()).collect();
        assert_eq!(failed, ["refused", "lost", "crashed", "hung", "setup", "new"]);
        assert_eq!(some.failures[0].name, "p1");
        assert_eq!(some.failures[0].message.as_deref(), Some("first"));
    }

    #[test]
    fn a_crash_and_a_hang_are_told_by_their_detail() {
        // As psobench writes them: what happened is in `detail`, and there is no `message`.
        let text = r#"{"results":[
            {"name":"a","kind":"calcul","status":"crashed","signature":"crashed:C0000005:amdxc64.dll","ms":null,
             "detail":"0xC0000005 (violation d'accès) dans amdxc64.dll+0x1A2B3C","message":null,"job":"a\\job.json"},
            {"name":"b","kind":"calcul","status":"hung","signature":"hung","ms":null,
             "detail":"aucune réponse après 60 s, processus arrêté","message":null,"job":"b\\job.json"},
            {"name":"c","kind":"graphique","status":"refused","signature":"refused:80070057","ms":0.4,
             "detail":"E_INVALIDARG (0x80070057) refus","message":"E_INVALIDARG (0x80070057) refus\nla suite","job":null},
            {"name":"d","kind":"calcul","status":"crashed","signature":"crashed:C0000409","ms":null,"detail":"","job":null}
        ]}"#;
        let failures = summarize(serde_json::from_str(text).unwrap()).failures;
        let said: Vec<Option<&str>> = failures.iter().map(|failure| failure.message.as_deref()).collect();
        assert_eq!(said[0], Some("0xC0000005 (violation d'accès) dans amdxc64.dll+0x1A2B3C"));
        assert_eq!(said[1], Some("aucune réponse après 60 s, processus arrêté"));
        // Where there is a message, its first line is still what is shown.
        assert_eq!(said[2], Some("E_INVALIDARG (0x80070057) refus"));
        assert_eq!(said[3], None);
    }

    #[test]
    fn a_report_without_results_validates_nothing() {
        let none = summarize(serde_json::from_str("{}").unwrap());
        assert_eq!((none.validated, none.total, none.failed), (0, 0, 0));
    }

    #[test]
    fn the_run_step_counts_one_line_per_pipeline() {
        let mut table = Table::default();
        let printed = [
            "Carte   : AMD Radeon RX 7900 XTX [1002:744C], pilote 32.0.32031.5009",
            "dxc     : 1.10 (tools\\dxc\\bin\\x64\\dxcompiler.dll)",
            "Dossier : psobench-corpus (3 pipeline(s), Shader Model 6.6)",
            "",
            "  pipeline  type       résultat          temps  détail",
        ];
        assert!(printed.iter().all(|line| !table.line(line)));
        assert_eq!(table.progress(), Progress { step: "run", done: 0, total: Some(3) });
        assert!(table.line("  boucles   calcul     réussi          13.0 ms"));
        assert!(table.line("  pipeline_x  calcul   PLANTÉ                   0xC0000005 dans amdxc64.dll"));
        assert!(table.line("  vagues    calcul     réussi           6.7 ms"));
        assert!(!table.line(""));
        assert!(!table.line("Bilan : 2 réussi(s), 1 planté(s)"));
        assert!(!table.line("Rapport : psobench-out\\rapport.json"));
        assert_eq!(table.progress(), Progress { step: "run", done: 3, total: Some(3) });
    }

    #[test]
    fn the_import_step_says_how_many_files_it_has_read() {
        let read = import_progress("  100 fichiers lus sur 210");
        assert_eq!(read, Some(Progress { step: "import", done: 100, total: Some(210) }));
        assert_eq!(import_progress("Source      : shader-replace (210 fichier(s) .hlsl)"), None);
        assert_eq!(import_progress(""), None);
    }

    #[test]
    fn the_error_of_psobench_is_told_without_its_name() {
        let finished = |stdout: &str, stderr: &str| Finished {
            code: Some(2),
            stdout: stdout.into(),
            stderr: stderr.into(),
        };
        assert_eq!(said(&finished("Source : x\n", "psobench : aucun fichier .hlsl dans x\n")), "aucun fichier .hlsl dans x");
        let printed: String = (1..=8).map(|n| format!("line {n}\n\n")).collect();
        assert_eq!(said(&finished(&printed, " \n")), "line 3\nline 4\nline 5\nline 6\nline 7\nline 8");
    }

    #[test]
    fn a_folder_of_compiled_shaders_alone_is_no_source() {
        let temp = tempfile::tempdir().unwrap();
        let (shipped, sources) = (temp.path().join("shader-replace"), temp.path().join("shaders"));
        fs::create_dir_all(shipped.join("nvidia-od")).unwrap();
        fs::write(shipped.join("0123456789abcdef.compute.dxil"), b"x").unwrap();
        let tried = [shipped.clone(), sources.clone()];
        let error = pick_source(&tried).unwrap_err().to_string();
        assert!(error.contains("holds no .hlsl") && error.contains("shader-replace"), "{error}");

        fs::create_dir_all(sources.join("replace").join("raw")).unwrap();
        fs::write(sources.join("replace").join("raw").join("0123456789abcdef.compute.HLSL"), b"x").unwrap();
        assert_eq!(pick_source(&tried).unwrap(), &sources);
        fs::write(shipped.join("nvidia-od").join("a.ps.hlsl"), b"x").unwrap();
        assert_eq!(pick_source(&tried).unwrap(), &shipped);

        // (What is missed is the first: a release's own folder of sources.)
        let missing = [temp.path().join("nowhere"), temp.path().join("shader-replace-of-dxil")];
        fs::create_dir_all(&missing[1]).unwrap();
        let error = pick_source(&missing).unwrap_err().to_string();
        assert!(error.contains("is missing") && error.contains("nowhere"), "{error}");
    }

    #[test]
    fn a_releases_sources_are_read_first_and_by_their_name() {
        let temp = tempfile::tempdir().unwrap();
        let tried = sources(temp.path());
        assert_eq!(tried[..2], [temp.path().join(SOURCES), temp.path().join(SOURCE)]);
        let shipped = temp.path().join(SOURCES).join("replace");
        fs::create_dir_all(&shipped).unwrap();
        fs::write(shipped.join("0123456789abcdef.compute.hlsl"), b"x").unwrap();
        assert_eq!(pick_source(&tried).unwrap(), &temp.path().join(SOURCES));
    }

    #[test]
    fn what_an_earlier_test_left_is_cleared_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("a folder with spaces");
        for left in [CORPUS, OUTPUT] {
            fs::create_dir_all(work.join(left).join("deeper")).unwrap();
            fs::write(work.join(left).join("deeper").join("old.hlsl"), b"x").unwrap();
        }
        fs::write(work.join(OUTPUT).join(REPORT), b"{}").unwrap();
        fs::write(work.join("mine.txt"), b"keep").unwrap();
        clear(&work).unwrap();
        assert!(!work.join(CORPUS).exists() && !work.join(OUTPUT).exists());
        assert_eq!(fs::read(work.join("mine.txt")).unwrap(), b"keep");
        // (Nothing to clear is no failure.)
        clear(&work).unwrap();
    }

    #[test]
    fn the_shaders_are_tested_in_the_first_folder_that_takes_a_file() {
        let temp = tempfile::tempdir().unwrap();
        // A file where the folder would be: nothing can be made below it.
        fs::write(temp.path().join("taken"), b"x").unwrap();
        let refused = temp.path().join("taken").join("psobench");
        let free = temp.path().join("made when asked").join("psobench");
        assert_eq!(first_writable([None, Some(refused.clone()), Some(free.clone())]).unwrap(), free);
        assert!(free.is_dir() && fs::read_dir(&free).unwrap().next().is_none(), "(made, and left empty)");
        assert!(first_writable([None, Some(refused)]).is_err());
    }

    fn bytes(folder: &Path) -> u64 {
        let below = fs::read_dir(folder).into_iter().flatten().flatten();
        below.map(|entry| if entry.path().is_dir() { bytes(&entry.path()) } else { entry.metadata().map_or(0, |file| file.len()) }).sum()
    }

    /// The real psobench over its own few shaders, where every folder has spaces in its name, and twice in the same
    /// one: `cargo test psobench::tests::spaces -- --ignored --nocapture`. Seconds, not minutes.
    #[test]
    #[ignore = "runs the real psobench on this PC's graphics card"]
    fn spaces_in_every_path_and_a_second_test_in_the_same_folder() {
        let _alone = alone();
        let Ok(exe) = locate() else {
            return;
        };
        let samples = exe.parent().unwrap().join("shaders");
        if !has_hlsl(&samples, 0) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let (source, work) = (temp.path().join("psobench shaders (copy)"), temp.path().join("Local Data").join("my psobench"));
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&work).unwrap();
        for sample in fs::read_dir(&samples).unwrap().flatten().filter(|entry| entry.path().is_file()) {
            fs::copy(sample.path(), source.join(sample.file_name())).unwrap();
        }
        let first = diagnose(&exe, &source, &work, &|_| {}).unwrap();
        println!("{first:#?}");
        assert!(first.total > 0 && first.validated + first.failed == first.total);
        assert!(work.join(CORPUS).is_dir() && work.join(OUTPUT).join(REPORT).is_file());
        // What the page holds a kept diagnostic against is what psobench wrote of the card it tested.
        let (adapter, driver) = (&first.adapter, first.driver.as_ref().unwrap());
        assert!(cards().iter().any(|card| card.adapter == *adapter && card.driver == *driver), "{:?}", cards());
        // What the first left does not stand in the way of the second, nor is it counted again.
        fs::write(work.join(CORPUS).join("left over.txt"), b"x").unwrap();
        let second = diagnose(&exe, &source, &work, &|_| {}).unwrap();
        assert_eq!((second.total, second.skipped), (first.total, first.skipped));
        assert!(!work.join(CORPUS).join("left over.txt").exists());
    }

    #[test]
    fn only_hlsl_and_what_it_includes_are_a_releases_sources() {
        for name in ["0123456789abcdef.compute.hlsl", "foliage_mesh_common.hlsli", "native-x.h"] {
            assert!(source_file(name), "{name}");
        }
        for name in ["psobench.exe", "a.hlsl.exe", "A.hlsl", "a b.hlsl", ".hlsl", "a..hlsl", "hlsl", "a.dxil", "é.hlsl"] {
            assert!(!source_file(name), "{name}");
        }
        assert!(source_folder("native-replace") && source_folder("raw"));
        assert!(!source_folder("..") && !source_folder("") && !source_folder("Raw") && !source_folder("a.b"));
    }

    #[test]
    fn this_pcs_cards_name_their_driver_as_four_numbers() {
        let context = psobench_context();
        println!("build {}, cards {:?}", context.build, context.cards);
        assert!(!context.build.is_empty());
        for card in &context.cards {
            assert!(!card.adapter.is_empty());
            assert_eq!(card.driver.split('.').filter(|part| part.parse::<u16>().is_ok()).count(), 4, "{card:?}");
        }
    }

    #[test]
    fn stopping_ends_what_psobench_started_as_well() {
        let _alone = alone();
        // cmd stands for psobench, and ping for the process it builds a pipeline in: ping keeps what it prints to
        // open for half a minute, unless it ends with cmd.
        let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("cmd.exe");
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let begun = std::time::Instant::now();
        let work = thread::spawn(move || {
            step(&shell, &dir, &[OsStr::new("/c"), OsStr::new("ping -n 30 127.0.0.1")], |_| {}).map(|done| done.code)
        });
        while CHILD.lock().unwrap().is_none() {
            assert!(begun.elapsed().as_secs() < 10, "cmd did not start");
            thread::sleep(std::time::Duration::from_millis(20));
        }
        thread::sleep(std::time::Duration::from_millis(500));
        stop();
        let error = work.join().unwrap().unwrap_err().to_string();
        assert_eq!(error, "The shader test was stopped.");
        assert!(begun.elapsed().as_secs() < 15, "ping outlived cmd: {:?}", begun.elapsed());
    }

    /// The whole test, for real, on this PC's card: `cargo test psobench -- --ignored --nocapture`.
    #[test]
    #[ignore = "runs the real psobench on this PC's graphics card: minutes"]
    fn the_real_psobench_reports_every_pipeline() {
        let _alone = alone();
        let Ok(exe) = locate() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let last = std::cell::Cell::new(None);
        let tried = sources(exe.parent().unwrap());
        let diagnostic = diagnose(&exe, pick_source(&tried).unwrap(), temp.path(), &|progress| last.set(Some(progress))).unwrap();
        println!("{diagnostic:#?}");
        let megabytes = |name: &str| bytes(&temp.path().join(name)) / (1 << 20);
        println!("left in the folder it worked in: {CORPUS} {} MB, {OUTPUT} {} MB", megabytes(CORPUS), megabytes(OUTPUT));
        assert!(diagnostic.total > 0 && diagnostic.validated + diagnostic.failed == diagnostic.total);
        assert!(!diagnostic.adapter.is_empty());
        // What the page holds a kept diagnostic against names the card and its driver in the same words.
        let known = cards().into_iter().any(|card| card.adapter == diagnostic.adapter && Some(card.driver) == diagnostic.driver);
        assert!(known, "{:?} is none of {:?}", (&diagnostic.adapter, &diagnostic.driver), cards());
        let last = last.get().unwrap();
        assert_eq!((last.step, last.total), ("run", Some(last.done)));
        assert_eq!(last.done, diagnostic.total + diagnostic.skipped);
    }
}

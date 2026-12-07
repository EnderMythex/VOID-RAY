//! xray-core (the tunnel) and sing-box (the TUN card): download, start, stop.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::settings::core_dir;
use crate::system::hidden_command;

/// Pinned core versions. Each archive is checked against its SHA-256 before it is
/// unpacked, since the cores run with the app's rights (administrator in TUN mode).
pub const XRAY_VERSION: &str = "26.11.9";
pub const SING_BOX_VERSION: &str = "1.14.8";

/// (archive, sha256) for this PC's architecture.
fn xray_asset() -> (&'static str, &'static str) {
    match std::env::consts::ARCH {
        "aarch64" => ("Xray-windows-arm64-v8a.zip", "9fdd48ff890e54ffdc37f92df9037c940fe4d4f914755b70cc644b97e9678a83"),
        "x86" => ("Xray-windows-32.zip", "a5b6d456688612b678d2d528626d192972c96e645ae4e1e7fbb2566421f60bce"),
        _ => ("Xray-windows-64.zip", "1262522266337b824f07beb8e1375786b437683b3890105469088f8e17e0a69d"),
    }
}

fn sing_box_asset() -> (&'static str, &'static str) {
    match std::env::consts::ARCH {
        "aarch64" => ("arm64", "20dbd31f7e016162159dc2028fb23ca48ac083ad71b7b99d881283093b5b3e9a"),
        "x86" => ("386", "c4ef1f4679e9fd7f560da2f6fbe2df729853572808e43013ec89888b4b77e743"),
        _ => ("amd64", "2d92eebbfe43cba7830eabac506309a97bf7ba6b2e8ba54543dc49baf3fb84f6"),
    }
}

type LogFn = Arc<dyn Fn(String) + Send + Sync>;
type CrashFn = Arc<dyn Fn() + Send + Sync>;

/// One background process whose output goes to the log and whose unexpected exit is reported.
pub struct CoreProcess {
    name: &'static str,
    child: Arc<Mutex<Option<Child>>>,
    stopping: Arc<AtomicBool>,
}

impl CoreProcess {
    pub fn new(name: &'static str) -> Self {
        Self { name, child: Arc::new(Mutex::new(None)), stopping: Arc::new(AtomicBool::new(false)) }
    }

    pub fn start(&self, exe: &Path, args: &[&str], log: LogFn, on_crash: CrashFn) -> Result<(), String> {
        self.stop();
        self.stopping.store(false, Ordering::SeqCst);
        let mut cmd = hidden_command(exe);
        cmd.args(args)
            .current_dir(exe.parent().unwrap_or(Path::new(".")))
            .env("XRAY_LOCATION_ASSET", exe.parent().unwrap_or(Path::new(".")))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("Impossible de démarrer {} : {e}", self.name))?;
        lifetime::bind(&child);

        let prefix = if self.name == "sing-box" { "[tun] " } else { "" };
        for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
                       child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)]
            .into_iter()
            .flatten()
        {
            let log = log.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    if !line.trim().is_empty() {
                        log(format!("{prefix}{line}"));
                    }
                }
            });
        }
        *self.child.lock().unwrap() = Some(child);

        // Watch for an exit nobody asked for.
        let (slot, stopping) = (self.child.clone(), self.stopping.clone());
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(400));
            let mut guard = slot.lock().unwrap();
            let Some(child) = guard.as_mut() else { return };
            if let Ok(Some(_)) = child.try_wait() {
                *guard = None;
                drop(guard);
                if !stopping.load(Ordering::SeqCst) {
                    on_crash();
                }
                return;
            }
        });
        Ok(())
    }

    /// Exit code if the process already died.
    pub fn exited(&self) -> Option<i32> {
        let mut guard = self.child.lock().unwrap();
        match guard.as_mut() {
            None => Some(-1),
            Some(c) => c.try_wait().ok().flatten().map(|s| s.code().unwrap_or(-1)),
        }
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().unwrap().take() {
            // sing-box must shut down cleanly or Windows keeps its routes and
            // firewall rules and the PC stays offline: ask first, kill if it hangs.
            if self.name == "sing-box" && crate::system::interrupt_process(child.id()) && wait_exit(&mut child, Duration::from_secs(4)) {
                return;
            }
            let _ = child.kill();
            wait_exit(&mut child, Duration::from_secs(3));
        }
    }
}

fn wait_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

// ------------------------------------------------------------------ lifetime

/// The cores must never outlive VOID-RAY: if the app is killed (crash, Task Manager, an
/// antivirus quarantine), a leftover sing-box keeps the "VOID-RAY" network card up, Windows
/// shows the VPN as connected, and the next start fails because that card already exists.
#[cfg(windows)]
pub mod lifetime {
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    struct Job(HANDLE);
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}
    static JOB: OnceLock<Option<Job>> = OnceLock::new();

    /// Puts a core in a job that Windows closes, killing it, when VOID-RAY's process ends.
    pub fn bind(child: &std::process::Child) {
        let job = JOB.get_or_init(|| unsafe {
            let handle = CreateJobObjectW(None, PCWSTR::null()).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of_val(&info) as u32,
            )
            .ok()?;
            Some(Job(handle))
        });
        if let Some(job) = job {
            unsafe {
                let _ = AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle()));
            }
        }
    }

    /// Ends xray / sing-box processes left by an earlier VOID-RAY (only ours: same folders).
    /// A leftover started as administrator can only be ended by an elevated VOID-RAY.
    /// Returns true when one was ended.
    pub fn kill_leftovers() -> bool {
        let dirs: Vec<String> = super::core_dirs().iter().map(|d| d.to_string_lossy().to_lowercase()).collect();
        let mut killed = false;
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
            let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
            while more {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
                if name == "xray.exe" || name == "sing-box.exe" {
                    if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, false, entry.th32ProcessID) {
                        let mut buf = [0u16; 1024];
                        let mut size = buf.len() as u32;
                        if QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size).is_ok() {
                            let path = PathBuf::from(String::from_utf16_lossy(&buf[..size as usize]));
                            let dir = path.parent().map(|d| d.to_string_lossy().to_lowercase()).unwrap_or_default();
                            if dirs.contains(&dir) && TerminateProcess(process, 1).is_ok() {
                                killed = true;
                            }
                        }
                        let _ = CloseHandle(process);
                    }
                }
                more = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
        }
        if killed {
            // Windows removes the leftover network card shortly after its process ends.
            std::thread::sleep(std::time::Duration::from_millis(800));
        }
        killed
    }
}

#[cfg(not(windows))]
pub mod lifetime {
    pub fn bind(_child: &std::process::Child) {}
    pub fn kill_leftovers() -> bool {
        false
    }
}

/// Where VOID-RAY looks for (and starts) its cores.
fn core_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![core_dir()];
    if let Some(here) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        dirs.push(here.join("core"));
        dirs.push(here);
    }
    dirs
}

// ------------------------------------------------------------------ install

fn exe_name(base: &str) -> String {
    if cfg!(windows) { format!("{base}.exe") } else { base.to_string() }
}

/// An xray.exe placed by hand next to VoidRay.exe wins; otherwise the managed copy in
/// %AppData%, only when it is the pinned version.
pub fn find_xray() -> Option<PathBuf> {
    let name = exe_name("xray");
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        if let Some(p) = [dir.join("core").join(&name), dir.join(&name)].into_iter().find(|p| p.exists()) {
            return Some(p);
        }
    }
    let managed = core_dir().join(&name);
    (managed.exists() && installed("xray", XRAY_VERSION)).then_some(managed)
}

fn version_file(core: &str) -> PathBuf {
    core_dir().join(format!("{core}.version"))
}

fn installed(core: &str, version: &str) -> bool {
    fs::read_to_string(version_file(core)).map(|v| v.trim() == version).unwrap_or(false)
}

async fn download(url: &str) -> Result<Vec<u8>, String> {
    let res = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| e.to_string())?
        .get(url)
        .header("User-Agent", "VoidRay/1.0")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {} ({url})", res.status().as_u16()));
    }
    Ok(res.bytes().await.map_err(|e| e.to_string())?.to_vec())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Downloads an archive, checks its SHA-256, then unpacks it into the core folder
/// (after ending any copy of the old core still running from there).
async fn install(url: String, sha256: &'static str, core: &'static str, version: &'static str) -> Result<(), String> {
    let bytes = download(&url).await?;
    let got = sha256_hex(&bytes);
    if got != sha256 {
        return Err(format!("{core} : empreinte SHA-256 inattendue ({got}), archive refusée."));
    }
    let dir = core_dir();
    tokio::task::spawn_blocking(move || {
        lifetime::kill_leftovers();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        unzip_flat(&bytes, &dir)?;
        fs::write(version_file(core), version).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Extracts every file of the archive (flattening folders) into `dir`.
fn unzip_flat(bytes: &[u8], dir: &Path) -> Result<(), String> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        if !entry.is_file() {
            continue;
        }
        // Only the file name is kept: no folders, so no path can leave `dir`.
        let name = entry.name().map_err(|e| e.to_string())?.into_owned();
        let Some(name) = Path::new(&name).file_name().map(|n| n.to_owned()) else { continue };
        let mut out = fs::File::create(dir.join(name)).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub async fn ensure_xray(log: &LogFn) -> Result<PathBuf, String> {
    if let Some(p) = find_xray() {
        return Ok(p);
    }
    let (asset, sha256) = xray_asset();
    log(format!("Installation du moteur Xray {XRAY_VERSION} ({asset})…"));
    let url = format!("https://github.com/XTLS/Xray-core/releases/download/v{XRAY_VERSION}/{asset}");
    install(url, sha256, "xray", XRAY_VERSION).await?;
    log("Moteur Xray installé.".into());
    find_xray().ok_or_else(|| "xray.exe introuvable après l'installation.".into())
}

pub async fn ensure_sing_box(log: &LogFn) -> Result<PathBuf, String> {
    let exe = core_dir().join(exe_name("sing-box"));
    if exe.exists() && installed("sing-box", SING_BOX_VERSION) {
        return Ok(exe);
    }
    let (arch, sha256) = sing_box_asset();
    log(format!("Installation du moteur TUN sing-box {SING_BOX_VERSION} ({arch})…"));
    let url = format!(
        "https://github.com/SagerNet/sing-box/releases/download/v{v}/sing-box-{v}-windows-{arch}.zip",
        v = SING_BOX_VERSION
    );
    install(url, sha256, "sing-box", SING_BOX_VERSION).await?;
    if !exe.exists() {
        return Err("sing-box.exe introuvable dans l'archive.".into());
    }
    log("Moteur TUN installé.".into());
    Ok(exe)
}

use anyhow::{bail, Context, Result};
use newbie_core::models::{py_float_str, tests_hash};
use newbie_core::redaction::{plain_text, redact_results, sanitize_compile_error, REVEAL_NONE, REVEAL_PRACTICE};
use newbie_core::{
    effective_limits, enforced_memory_mb, mem_limit_mb, memory_note, over_memory_limit, HostSettings,
    Language, Problem, TestCase, DETAIL_HEAD, GRADER_VERSION, OUTPUT_LIMIT_BYTES, RUN_OUTPUT_MAX,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

use crate::checkers::{run_checker, show_diff};
use crate::sandbox::{
    apply_process_sandbox, is_linux_root, prepare_workspace, sandbox_identity, JobResources,
    SandboxScope, PRIVILEGE_REFUSED_MARKER, PRIVILEGE_REFUSED_RC, SANDBOX_REFUSED_MARKER,
    SANDBOX_REFUSED_RC,
};

pub const SPAWN_FAILED_RC: i32 = 127;
pub const SPAWN_FAILED_MARKER: &str = "GRADER_SPAWN_FAILED";

const SIGNAL_HINTS: &[(&str, &str)] = &[
    (
        "SIGSEGV",
        "Segmentation fault (array out of bounds / stack overflow?)",
    ),
    (
        "SIGABRT",
        "Aborted (assert / uncaught exception / malloc failure?)",
    ),
    ("SIGFPE", "Floating point exception (divide by zero?)"),
    ("SIGBUS", "Bus error (bad memory access)"),
    ("SIGXCPU", "CPU limit exceeded"),
    ("SIGXFSZ", "File size limit exceeded"),
];

const OOM_WORDS: &[&str] = &[
    "bad_alloc",
    "out of memory",
    "MemoryError",
    "cannot allocate",
    "std::bad_alloc",
];

#[derive(Debug, Error)]
#[error("{0}")]
pub struct CompileError(pub String);

#[derive(Debug, Error)]
#[error("{0}")]
pub struct SandboxUnavailable(pub String);

#[derive(Debug, Error)]
pub enum GraderError {
    #[error("compile error: {0}")]
    Compile(#[from] CompileError),
    #[error("sandbox unavailable: {0}")]
    Sandbox(#[from] SandboxUnavailable),
    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Copy)]
pub enum SandboxMode {
    None,
    Compile { memory_mb: i64, time_limit: f64 },
    Runtime { memory_mb: i64, time_limit: f64 },
}

#[derive(Debug, Clone)]
pub struct BoundedResult {
    pub stdout: String,
    pub stderr: String,
    pub returncode: Option<i32>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct RunOneResult {
    pub stdout: String,
    pub stderr: String,
    pub wall_s: f64,
    pub cpu_s: f64,
    pub peak_mb: f64,
    pub returncode: Option<i32>,
    pub killed: bool,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct TestJudgement {
    pub verdict: String,
    pub wall_s: f64,
    pub cpu_s: f64,
    pub peak_mb: f64,
    pub detail: String,
    pub actual_stdout: String,
}

fn env_float(name: &str, default: f64) -> f64 {
    match std::env::var(name) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed == "0" {
                return default;
            }
            match trimmed.parse::<f64>() {
                Ok(v) if v.is_finite() => v,
                _ => default,
            }
        }
        Err(_) => default,
    }
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub fn sample_interval() -> Duration {
    let cpu = newbie_core::cpu_quota();
    let default = if cpu > 1.0 { 0.005 } else { 0.02 };
    Duration::from_secs_f64(env_float("GRADER_SAMPLE_INTERVAL", default).max(0.001))
}

pub fn compile_timeout() -> f64 {
    let cpu = newbie_core::cpu_quota();
    let default = if cpu > 1.0 { 60.0 } else { 90.0 };
    env_float("GRADER_COMPILE_TIMEOUT", default)
}

pub fn compile_memory_mb() -> i64 {
    env_float("GRADER_COMPILE_MEMORY_MB", 0.0) as i64
}

pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn grader_exe() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("GRADER_BIN") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if exe.file_stem().and_then(|s| s.to_str()) == Some("newbie-grader") {
            return Some(exe);
        }
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("newbie-grader");
            if sibling.is_file() {
                return Some(sibling);
            }
            if let Some(parent) = dir.parent() {
                let target_bin = parent.join("newbie-grader");
                if target_bin.is_file() {
                    return Some(target_bin);
                }
            }
        }
    }
    find_in_path("newbie-grader")
}

pub fn judge_env(tmpdir: Option<&str>, scope: Option<&SandboxScope>) -> Result<BTreeMap<String, String>> {
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin:/usr/local/bin".into());
    let tmp = tmpdir.unwrap_or("/tmp");
    let mut env = BTreeMap::new();
    env.insert("PATH".into(), path);
    env.insert("LANG".into(), "C.UTF-8".into());
    env.insert("LC_ALL".into(), "C.UTF-8".into());
    env.insert("HOME".into(), tmp.into());
    env.insert("TMPDIR".into(), tmp.into());
    env.insert("GOCACHE".into(), tmp.into());
    env.insert("GOPATH".into(), tmp.into());
    env.insert("GOMODCACHE".into(), tmp.into());
    env.insert("CARGO_HOME".into(), tmp.into());
    env.insert("RUSTUP_HOME".into(), tmp.into());
    env.insert("GRADLE_USER_HOME".into(), tmp.into());
    env.insert("MAVEN_OPTS".into(), format!("-Djava.io.tmpdir={}", tmp));
    if let Some(s) = scope {
        env.extend(s.launch_environment(tmpdir)?);
    }
    if env_flag("GRADER_REQUIRE_NETNS") {
        env.insert("GRADER_REQUIRE_NETNS".into(), "1".into());
    }
    Ok(env)
}

fn cxx_pch_flags() -> Vec<String> {
    let raw = std::env::var("GRADER_CXX_PCH_DIR")
        .unwrap_or_else(|_| "/usr/local/lib/newbiegrader/pch/cxx".into());
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let root = Path::new(trimmed);
    if root.join("bits").join("stdc++.h.gch").is_file() {
        vec!["-I".into(), trimmed.into()]
    } else {
        Vec::new()
    }
}

fn round_n(val: f64, decimals: i32) -> f64 {
    let factor = 10_f64.powi(decimals);
    (val * factor).round() / factor
}

// ---------- Supervisor (--supervise) & Linux descendant reaping ----------

#[cfg(target_os = "linux")]
fn proc_children() -> HashMap<i32, i32> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<i32>() else {
            continue;
        };
        if let Ok(stat_txt) = fs::read_to_string(entry.path().join("stat")) {
            if let Some((_, rest)) = stat_txt.rsplit_once(')') {
                let mut parts = rest.split_whitespace();
                let _state = parts.next();
                if let Some(Ok(ppid)) = parts.next().map(|s| s.parse::<i32>()) {
                    map.insert(pid, ppid);
                }
            }
        }
    }
    map
}

#[cfg(target_os = "linux")]
fn descendants(root: i32) -> HashSet<i32> {
    let parents = proc_children();
    let mut desc = HashSet::from([root]);
    loop {
        let mut added = false;
        for (&pid, &ppid) in &parents {
            if desc.contains(&ppid) && desc.insert(pid) {
                added = true;
            }
        }
        if !added {
            desc.remove(&root);
            return desc;
        }
    }
}

#[cfg(target_os = "linux")]
fn cleanup_linux_descendants() {
    let me = unsafe { libc::getpid() };
    loop {
        let children = descendants(me);
        for sig in [libc::SIGSTOP, libc::SIGKILL] {
            for &pid in &children {
                unsafe {
                    libc::kill(pid, sig);
                }
            }
        }
        loop {
            let mut status: libc::c_int = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid == 0 {
                break;
            }
            if pid < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ECHILD) {
                    return;
                }
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

static SUPERVISOR_STOPPED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn supervisor_sig_handler(_sig: libc::c_int) {
    SUPERVISOR_STOPPED.store(true, Ordering::SeqCst);
}

pub fn supervise_entrypoint(
    pid_file: &Path,
    expected_parent: i32,
    sandbox_mode: SandboxMode,
    command: &[String],
) -> i32 {
    let spawn_failed = |msg: &str| -> i32 {
        eprintln!("[judge_runner] {}: {}", SPAWN_FAILED_MARKER, msg);
        SPAWN_FAILED_RC
    };

    if command.is_empty() {
        return spawn_failed("empty command");
    }

    // Handshake: wait for parent's NUL byte before starting untrusted code.
    let mut handshake = [0u8; 1];
    let n = unsafe { libc::read(0, handshake.as_mut_ptr() as *mut libc::c_void, 1) };
    if n != 1 || handshake[0] != 0 {
        return spawn_failed("supervisor handshake was not received");
    }

    SUPERVISOR_STOPPED.store(false, Ordering::SeqCst);
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGTERM, supervisor_sig_handler as *const () as usize);
        libc::signal(libc::SIGINT, supervisor_sig_handler as *const () as usize);
    }

    #[cfg(target_os = "linux")]
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
            return spawn_failed("cannot enable child subreaper");
        }
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
            return spawn_failed("cannot monitor supervisor owner");
        }
        if libc::getppid() != expected_parent {
            SUPERVISOR_STOPPED.store(true, Ordering::SeqCst);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = expected_parent;

    if SUPERVISOR_STOPPED.load(Ordering::SeqCst) {
        return 124;
    }

    let launch_id = match crate::sandbox::load_launch_identity_from_env() {
        Ok(v) => v,
        Err(e) => return spawn_failed(&e.to_string()),
    };

    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mode_copy = sandbox_mode;
        let id_copy = launch_id.clone();
        unsafe {
            cmd.pre_exec(move || {
                match mode_copy {
                    SandboxMode::None => {
                        let _ = libc::setsid();
                    }
                    SandboxMode::Compile {
                        memory_mb,
                        time_limit,
                    } => {
                        if let Err(e) =
                            apply_process_sandbox(memory_mb, time_limit, false, id_copy.as_ref())
                        {
                            eprintln!("[grader] FATAL: {}; {}", PRIVILEGE_REFUSED_MARKER, e);
                            libc::_exit(PRIVILEGE_REFUSED_RC);
                        }
                    }
                    SandboxMode::Runtime {
                        memory_mb,
                        time_limit,
                    } => {
                        if let Err(e) =
                            apply_process_sandbox(memory_mb, time_limit, true, id_copy.as_ref())
                        {
                            eprintln!("[grader] FATAL: {}; {}", PRIVILEGE_REFUSED_MARKER, e);
                            libc::_exit(PRIVILEGE_REFUSED_RC);
                        }
                    }
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    let _ = (sandbox_mode, launch_id);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return spawn_failed(&e.to_string()),
    };

    if let Err(e) = fs::write(pid_file, child.id().to_string()) {
        let _ = child.kill();
        let _ = child.wait();
        #[cfg(target_os = "linux")]
        cleanup_linux_descendants();
        return spawn_failed(&e.to_string());
    }

    let rc = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    break status
                        .code()
                        .unwrap_or_else(|| -status.signal().unwrap_or(1));
                }
                #[cfg(not(unix))]
                {
                    break status.code().unwrap_or(1);
                }
            }
            Ok(None) => {
                if SUPERVISOR_STOPPED.load(Ordering::SeqCst) {
                    break 124;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break 1,
        }
    };

    #[cfg(target_os = "linux")]
    cleanup_linux_descendants();

    #[cfg(not(target_os = "linux"))]
    {
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    if rc < 0 {
        #[cfg(unix)]
        unsafe {
            let sig = -rc;
            if sig != libc::SIGKILL {
                libc::signal(sig, libc::SIG_DFL);
            }
            libc::kill(libc::getpid(), sig);
        }
    }
    rc
}

fn sample_rss_mb(pid: u32) -> f64 {
    #[cfg(target_os = "linux")]
    {
        let status_path = format!("/proc/{}/status", pid);
        match fs::read_to_string(status_path) {
            Ok(txt) => {
                for line in txt.lines() {
                    if let Some(rest) = line.strip_prefix("VmHWM:") {
                        if let Some(kb_str) = rest.split_whitespace().next() {
                            if let Ok(kb) = kb_str.parse::<f64>() {
                                return kb / 1024.0;
                            }
                        }
                    }
                }
                return 0.0;
            }
            Err(_) => return 0.0,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Ok(out) = Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout);
            if let Some(first) = s.split_whitespace().next() {
                if let Ok(kb) = first.parse::<f64>() {
                    return kb / 1024.0;
                }
            }
        }
        0.0
    }
}

fn cpu_children_seconds() -> f64 {
    #[cfg(unix)]
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) == 0 {
            let u = usage.ru_utime.tv_sec as f64 + (usage.ru_utime.tv_usec as f64) / 1e6;
            let s = usage.ru_stime.tv_sec as f64 + (usage.ru_stime.tv_usec as f64) / 1e6;
            return u + s;
        }
    }
    0.0
}

fn read_bounded_stream<R: Read + Send + 'static>(
    mut stream: R,
    limit: usize,
    overflow: Arc<AtomicBool>,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let remaining = limit.saturating_sub(buf.len());
                    let take = n.min(remaining);
                    buf.extend_from_slice(&chunk[..take]);
                    if n > remaining {
                        overflow.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
        buf
    })
}

fn normalize_newlines(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

pub fn run_bounded(
    command: &[String],
    stdin_data: &str,
    timeout_s: f64,
    output_limit: usize,
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    sandbox_mode: SandboxMode,
    containment: Option<&JobResources>,
    mut sample_cb: Option<&mut dyn FnMut(u32)>,
) -> Result<BoundedResult> {
    let started = Instant::now();
    let overflow = Arc::new(AtomicBool::new(false));
    let tmp = tempfile::Builder::new().prefix("judge_supervisor_").tempdir()?;
    let pid_file = tmp.path().join("pid");

    let mut child = if let Some(exe) = grader_exe() {
        let mut c = Command::new(exe);
        c.arg("--supervise")
            .arg(&pid_file)
            .arg(std::process::id().to_string());
        match sandbox_mode {
            SandboxMode::None => {}
            SandboxMode::Compile {
                memory_mb,
                time_limit,
            } => {
                c.arg("--compile-sandbox")
                    .arg(memory_mb.to_string())
                    .arg(py_float_str(time_limit));
            }
            SandboxMode::Runtime {
                memory_mb,
                time_limit,
            } => {
                c.arg("--sandbox")
                    .arg(memory_mb.to_string())
                    .arg(py_float_str(time_limit));
            }
        }
        c.arg("--").args(command);
        c
    } else {
        // Fallback when running unit tests without compiled `newbie-grader` binary
        let mut c = Command::new(&command[0]);
        c.args(&command[1..]);
        c
    };

    child
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(env);
    if let Some(d) = cwd {
        child.current_dir(d);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            child.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    let using_supervisor = child
        .get_args()
        .next()
        .and_then(|a| a.to_str())
        == Some("--supervise");

    let mut proc_child: Child = child.spawn()?;

    if let Some(res) = containment {
        if let Err(e) = res.attach(proc_child.id()) {
            let _ = proc_child.kill();
            let _ = proc_child.wait();
            return Err(e);
        }
    }

    let stdout_pipe = proc_child.stdout.take().context("missing stdout pipe")?;
    let stderr_pipe = proc_child.stderr.take().context("missing stderr pipe")?;
    let mut stdin_pipe = proc_child.stdin.take().context("missing stdin pipe")?;

    let out_handle = read_bounded_stream(stdout_pipe, output_limit, Arc::clone(&overflow));
    let err_handle = read_bounded_stream(stderr_pipe, output_limit, Arc::clone(&overflow));

    let stdin_bytes = stdin_data.as_bytes().to_vec();
    let in_handle = std::thread::spawn(move || {
        if using_supervisor {
            let _ = stdin_pipe.write_all(&[0u8]);
        }
        let _ = stdin_pipe.write_all(&stdin_bytes);
        let _ = stdin_pipe.flush();
        drop(stdin_pipe);
    });

    let mut reason = String::new();
    let mut child_pid: Option<u32> = if using_supervisor {
        None
    } else {
        Some(proc_child.id())
    };
    let timeout_dur = Duration::from_secs_f64(timeout_s.max(0.001));
    let poll_interval = sample_interval().min(Duration::from_millis(5));
    let mut exit_status = None;

    loop {
        match proc_child.try_wait()? {
            Some(status) => {
                exit_status = Some(status);
                break;
            }
            None => {
                if overflow.load(Ordering::SeqCst) {
                    reason = "ole".into();
                    break;
                }
                if started.elapsed() >= timeout_dur {
                    reason = "timeout".into();
                    break;
                }
                if let Some(ref mut cb) = sample_cb {
                    if child_pid.is_none() {
                        if let Ok(txt) = fs::read_to_string(&pid_file) {
                            if let Ok(p) = txt.trim().parse::<u32>() {
                                child_pid = Some(p);
                            }
                        }
                    }
                    if let Some(cpid) = child_pid {
                        cb(cpid);
                    }
                }
                std::thread::sleep(poll_interval);
            }
        }
    }

    if exit_status.is_none() {
        #[cfg(unix)]
        unsafe {
            libc::kill(proc_child.id() as libc::pid_t, libc::SIGTERM);
        }
        #[cfg(target_os = "macos")]
        unsafe {
            libc::killpg(proc_child.id() as libc::pid_t, libc::SIGKILL);
        }
        #[cfg(not(unix))]
        let _ = proc_child.kill();
    }

    let final_status = match exit_status {
        Some(s) => s,
        None => proc_child.wait()?,
    };

    let _ = in_handle.join();
    let stdout_raw = out_handle.join().unwrap_or_default();
    let stderr_raw = err_handle.join().unwrap_or_default();

    if overflow.load(Ordering::SeqCst) && reason.is_empty() {
        reason = "ole".into();
    }

    #[cfg(unix)]
    let returncode = {
        use std::os::unix::process::ExitStatusExt;
        Some(
            final_status
                .code()
                .unwrap_or_else(|| -final_status.signal().unwrap_or(1)),
        )
    };
    #[cfg(not(unix))]
    let returncode = final_status.code();

    Ok(BoundedResult {
        stdout: normalize_newlines(&stdout_raw),
        stderr: normalize_newlines(&stderr_raw),
        returncode,
        reason,
    })
}

// ---------- Compilation & execution ----------

fn is_job_tmp(path: &Path) -> bool {
    let Ok(rp) = fs::canonicalize(path) else {
        return false;
    };
    let tmpbase = fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    rp == tmpbase || rp.starts_with(&tmpbase)
}

#[cfg(unix)]
fn chmod_job_path(path: &Path, mode: u32, is_dir: bool, scope: Option<&SandboxScope>) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    if is_dir {
        flags |= libc::O_DIRECTORY;
    }
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let res = (|| -> Result<()> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if !is_dir && (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            bail!("not a regular executable");
        }
        if !is_dir && is_linux_root() {
            let (uid, _) = sandbox_identity(scope)?;
            if st.st_uid != uid {
                return Ok(());
            }
        }
        if unsafe { libc::fchmod(fd, mode as libc::mode_t) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    })();
    unsafe { libc::close(fd) };
    res
}

fn compile_command(
    cmd: &[String],
    workdir: &Path,
    scope: Option<&SandboxScope>,
) -> std::result::Result<BoundedResult, GraderError> {
    prepare_workspace(workdir, None, scope).map_err(|e| SandboxUnavailable(e.to_string()))?;
    let mem_mb = compile_memory_mb();
    let timeout = compile_timeout();
    let sandbox_mode = if cfg!(unix) && (mem_mb > 0 || is_linux_root()) {
        SandboxMode::Compile {
            memory_mb: mem_mb,
            time_limit: timeout,
        }
    } else {
        SandboxMode::None
    };
    let env = judge_env(Some(&workdir.to_string_lossy()), scope)
        .map_err(|e| SandboxUnavailable(e.to_string()))?;
    let res = run_bounded(
        cmd,
        "",
        timeout,
        OUTPUT_LIMIT_BYTES,
        &env,
        Some(workdir),
        sandbox_mode,
        None,
        None,
    )
    .map_err(|_| SandboxUnavailable("compiler could not be started (not a verdict)".into()))?;

    if res.returncode == Some(SPAWN_FAILED_RC) && res.stderr.contains(SPAWN_FAILED_MARKER) {
        return Err(SandboxUnavailable("compiler could not be started (not a verdict)".into()).into());
    }
    if res.returncode == Some(PRIVILEGE_REFUSED_RC)
        && res.stderr.contains(PRIVILEGE_REFUSED_MARKER)
    {
        return Err(SandboxUnavailable("compiler privilege drop failed (not a verdict)".into()).into());
    }
    if res.reason == "timeout" {
        return Err(CompileError("compilation exceeded its time limit".into()).into());
    }
    if res.reason == "ole" {
        return Err(CompileError("compiler output exceeded its limit".into()).into());
    }
    Ok(res)
}

pub fn prepare_command(
    src: &Path,
    workdir: &Path,
    scope: Option<&SandboxScope>,
) -> std::result::Result<(Vec<String>, String, String), GraderError> {
    let ext = src
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s))
        .unwrap_or_default();
    let lang = Language::from_ext(&ext).ok_or_else(|| {
        GraderError::Other(anyhow::anyhow!(
            "Unsupported extension '{}'. Supported: .py .cpp .c .java .js .go .rs",
            ext
        ))
    })?;
    let abs_src = fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    let src_name = abs_src
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    match lang {
        Language::Python => {
            let py = std::env::var("GRADER_PYTHON")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| find_in_path("python3").map(|p| p.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "python3".into());
            Ok((
                vec![py, abs_src.to_string_lossy().into_owned()],
                format!("python {}", src_name),
                String::new(),
            ))
        }
        Language::Node => {
            if find_in_path("node").is_none() {
                return Err(GraderError::Other(anyhow::anyhow!("node not found in PATH")));
            }
            Ok((
                vec!["node".into(), abs_src.to_string_lossy().into_owned()],
                format!("node {}", src_name),
                String::new(),
            ))
        }
        Language::Cpp => {
            let comp = find_in_path("g++")
                .or_else(|| find_in_path("clang++"))
                .ok_or_else(|| {
                    GraderError::Other(anyhow::anyhow!("No C++ compiler (g++/clang++) found"))
                })?;
            let exe = workdir.join("sol");
            let mut args = vec![comp.to_string_lossy().into_owned()];
            args.extend(cxx_pch_flags());
            args.extend([
                "-O2".into(),
                "-std=c++17".into(),
                "-Wall".into(),
                "-Wextra".into(),
                "-o".into(),
                exe.to_string_lossy().into_owned(),
                abs_src.to_string_lossy().into_owned(),
            ]);
            let r = compile_command(&args, workdir, scope)?;
            if r.returncode != Some(0) {
                let msg = if !r.stderr.is_empty() {
                    r.stderr
                } else if !r.stdout.is_empty() {
                    r.stdout
                } else {
                    "compile failed".into()
                };
                return Err(CompileError(msg).into());
            }
            let comp_name = comp
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            Ok((
                vec![exe.to_string_lossy().into_owned()],
                format!("{} -O2 -Wall {}", comp_name, src_name),
                r.stderr.trim().to_string(),
            ))
        }
        Language::C => {
            let comp = find_in_path("gcc")
                .or_else(|| find_in_path("clang"))
                .ok_or_else(|| GraderError::Other(anyhow::anyhow!("No C compiler found")))?;
            let exe = workdir.join("sol");
            let args = vec![
                comp.to_string_lossy().into_owned(),
                "-O2".into(),
                "-std=c11".into(),
                "-Wall".into(),
                "-Wextra".into(),
                "-o".into(),
                exe.to_string_lossy().into_owned(),
                abs_src.to_string_lossy().into_owned(),
            ];
            let r = compile_command(&args, workdir, scope)?;
            if r.returncode != Some(0) {
                let msg = if !r.stderr.is_empty() {
                    r.stderr
                } else if !r.stdout.is_empty() {
                    r.stdout
                } else {
                    "compile failed".into()
                };
                return Err(CompileError(msg).into());
            }
            let comp_name = comp
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            Ok((
                vec![exe.to_string_lossy().into_owned()],
                format!("{} -O2 -Wall {}", comp_name, src_name),
                r.stderr.trim().to_string(),
            ))
        }
        Language::Java => {
            if find_in_path("javac").is_none() || find_in_path("java").is_none() {
                return Err(GraderError::Other(anyhow::anyhow!("javac/java not found")));
            }
            let args = vec![
                "javac".into(),
                "-Xlint:all".into(),
                "-d".into(),
                workdir.to_string_lossy().into_owned(),
                abs_src.to_string_lossy().into_owned(),
            ];
            let r = compile_command(&args, workdir, scope)?;
            if r.returncode != Some(0) {
                let msg = if !r.stderr.is_empty() {
                    r.stderr
                } else if !r.stdout.is_empty() {
                    r.stdout
                } else {
                    "compile failed".into()
                };
                return Err(CompileError(msg).into());
            }
            let cls = abs_src
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            Ok((
                vec![
                    "java".into(),
                    "-cp".into(),
                    workdir.to_string_lossy().into_owned(),
                    cls.clone(),
                ],
                format!("javac {} && java {}", src_name, cls),
                r.stderr.trim().to_string(),
            ))
        }
        Language::Go => {
            if find_in_path("go").is_none() {
                return Err(GraderError::Other(anyhow::anyhow!("go not found")));
            }
            let exe = workdir.join("sol");
            let args = vec![
                "go".into(),
                "build".into(),
                "-o".into(),
                exe.to_string_lossy().into_owned(),
                abs_src.to_string_lossy().into_owned(),
            ];
            let r = compile_command(&args, workdir, scope)?;
            if r.returncode != Some(0) {
                let msg = if !r.stderr.is_empty() {
                    r.stderr
                } else if !r.stdout.is_empty() {
                    r.stdout
                } else {
                    "compile failed".into()
                };
                return Err(CompileError(msg).into());
            }
            Ok((
                vec![exe.to_string_lossy().into_owned()],
                format!("go build {}", src_name),
                r.stderr.trim().to_string(),
            ))
        }
        Language::Rust => {
            if find_in_path("rustc").is_none() {
                return Err(GraderError::Other(anyhow::anyhow!("rustc not found")));
            }
            let exe = workdir.join("sol");
            let args = vec![
                "rustc".into(),
                "-O".into(),
                "-o".into(),
                exe.to_string_lossy().into_owned(),
                abs_src.to_string_lossy().into_owned(),
            ];
            let r = compile_command(&args, workdir, scope)?;
            if r.returncode != Some(0) {
                let msg = if !r.stderr.is_empty() {
                    r.stderr
                } else if !r.stdout.is_empty() {
                    r.stdout
                } else {
                    "compile failed".into()
                };
                return Err(CompileError(msg).into());
            }
            Ok((
                vec![exe.to_string_lossy().into_owned()],
                format!("rustc -O {}", src_name),
                r.stderr.trim().to_string(),
            ))
        }
    }
}

fn run_cwd(cmd: &[String]) -> Option<PathBuf> {
    if cmd.len() >= 3 {
        let name = Path::new(&cmd[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if (name == "java" || name == "java.exe") && cmd[1] == "-cp" {
            return Some(PathBuf::from(&cmd[2]));
        }
    }
    if let Some(first) = cmd.first() {
        let p = Path::new(first);
        if p.file_stem().and_then(|s| s.to_str()) == Some("sol") {
            return p.parent().map(|d| d.to_path_buf());
        }
    }
    for arg in cmd.iter().skip(1) {
        let p = Path::new(arg);
        if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
            if matches!(ext.to_ascii_lowercase().as_str(), "py" | "pyw" | "js") && p.is_file() {
                return p.parent().map(|d| d.to_path_buf());
            }
        }
    }
    None
}

fn sig_name(sig: i32) -> String {
    match sig {
        libc::SIGSEGV => "SIGSEGV".into(),
        libc::SIGABRT => "SIGABRT".into(),
        libc::SIGFPE => "SIGFPE".into(),
        libc::SIGBUS => "SIGBUS".into(),
        libc::SIGXCPU => "SIGXCPU".into(),
        libc::SIGXFSZ => "SIGXFSZ".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGTERM => "SIGTERM".into(),
        _ => format!("SIG{}", sig),
    }
}

pub fn run_one(
    cmd: &[String],
    stdin_data: &str,
    time_limit: f64,
    memory_mb: i64,
    lang: Option<Language>,
    scope: Option<&SandboxScope>,
) -> RunOneResult {
    let start = Instant::now();
    let cpu0 = cpu_children_seconds();
    let cwd = run_cwd(cmd);

    #[cfg(unix)]
    {
        if let Some(ref cdir) = cwd {
            if is_job_tmp(cdir) {
                let mut already_owned = false;
                if is_linux_root() {
                    use std::os::unix::fs::MetadataExt;
                    if let (Ok(meta), Ok((uid, _))) =
                        (fs::metadata(cdir), sandbox_identity(scope))
                    {
                        already_owned = meta.uid() == uid;
                    }
                }
                if !already_owned {
                    if chmod_job_path(cdir, 0o755, true, scope).is_err() {
                        return RunOneResult {
                            stdout: String::new(),
                            stderr: "unsafe execution path".into(),
                            wall_s: 0.0,
                            cpu_s: 0.0,
                            peak_mb: 0.0,
                            returncode: Some(PRIVILEGE_REFUSED_RC),
                            killed: false,
                            reason: "sandbox-unavailable".into(),
                        };
                    }
                }
            }
        }
        if let Some(first) = cmd.first() {
            let p = Path::new(first);
            if p.is_file() && p.parent().map(is_job_tmp).unwrap_or(false) {
                if chmod_job_path(p, 0o755, false, scope).is_err() {
                    return RunOneResult {
                        stdout: String::new(),
                        stderr: "unsafe execution path".into(),
                        wall_s: 0.0,
                        cpu_s: 0.0,
                        peak_mb: 0.0,
                        returncode: Some(PRIVILEGE_REFUSED_RC),
                        killed: false,
                        reason: "sandbox-unavailable".into(),
                    };
                }
            }
        }
    }

    let tmp_str = cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
    let env = match judge_env(tmp_str.as_deref(), scope) {
        Ok(e) => e,
        Err(e) => {
            return RunOneResult {
                stdout: String::new(),
                stderr: e.to_string(),
                wall_s: 0.0,
                cpu_s: 0.0,
                peak_mb: 0.0,
                returncode: Some(PRIVILEGE_REFUSED_RC),
                killed: false,
                reason: "sandbox-unavailable".into(),
            };
        }
    };

    let mode = if cfg!(unix) {
        SandboxMode::Runtime {
            memory_mb: enforced_memory_mb(memory_mb, lang),
            time_limit,
        }
    } else {
        SandboxMode::None
    };

    let mut peak = 0.0_f64;
    let mut sample_cb = |pid: u32| {
        let v = sample_rss_mb(pid);
        if v > peak {
            peak = v;
        }
    };

    let bounded = match run_bounded(
        cmd,
        stdin_data,
        time_limit,
        OUTPUT_LIMIT_BYTES,
        &env,
        cwd.as_deref(),
        mode,
        None,
        Some(&mut sample_cb),
    ) {
        Ok(r) => r,
        Err(e) => {
            return RunOneResult {
                stdout: String::new(),
                stderr: e.to_string(),
                wall_s: start.elapsed().as_secs_f64(),
                cpu_s: 0.0,
                peak_mb: 0.0,
                returncode: Some(-1),
                killed: false,
                reason: "spawn-fail".into(),
            };
        }
    };

    let mut reason = bounded.reason;
    let rc = bounded.returncode;
    let err = bounded.stderr;
    let out = bounded.stdout;

    if rc == Some(PRIVILEGE_REFUSED_RC) && err.contains(PRIVILEGE_REFUSED_MARKER) {
        reason = "sandbox-unavailable".into();
    }
    if rc == Some(SANDBOX_REFUSED_RC) && err.contains(SANDBOX_REFUSED_MARKER) {
        reason = "sandbox-unavailable".into();
    }
    if rc == Some(SPAWN_FAILED_RC) && err.contains(SPAWN_FAILED_MARKER) {
        reason = "spawn-fail".into();
    }
    if reason.is_empty() {
        if let Some(code) = rc {
            if code < 0 {
                let sig = -code;
                reason = match sig {
                    libc::SIGKILL => "sigkill".into(),
                    libc::SIGXCPU => "timeout".into(),
                    libc::SIGXFSZ => "ole".into(),
                    _ => format!("signal:{}", sig_name(sig)),
                };
            }
        }
    }
    if reason.is_empty() && !err.is_empty() {
        let lowered = err.to_ascii_lowercase();
        if OOM_WORDS
            .iter()
            .any(|w| lowered.contains(&w.to_ascii_lowercase()))
        {
            let high_peak = if memory_mb > 0 {
                peak > (memory_mb as f64) * 0.5
            } else {
                false
            };
            if matches!(rc, Some(-9) | Some(137)) || high_peak {
                reason = "oom".into();
            }
        }
    }

    let wall_s = start.elapsed().as_secs_f64();
    let cpu_s = (cpu_children_seconds() - cpu0).max(0.0);
    let killed = reason == "timeout" || reason == "ole";

    RunOneResult {
        stdout: out,
        stderr: err,
        wall_s,
        cpu_s,
        peak_mb: peak,
        returncode: if reason == "timeout" { None } else { rc },
        killed,
        reason,
    }
}

pub fn judge_test(
    cmd: &[String],
    tc: &TestCase,
    prob: &Problem,
    strict: bool,
    verbose: bool,
    lang: Option<Language>,
    diagnostics: bool,
    reveal_failed: bool,
    scope: Option<&SandboxScope>,
) -> std::result::Result<TestJudgement, SandboxUnavailable> {
    let samples = prob.sample_names();
    let diag = diagnostics && (samples.contains(&tc.name) || reveal_failed);
    let res = run_one(cmd, &tc.input, prob.time_limit, prob.memory_limit, lang, scope);
    let (wall, cpu, mem) = (res.wall_s, res.cpu_s, res.peak_mb);
    let actual: String = if diag {
        res.stdout.chars().take(2000).collect()
    } else {
        String::new()
    };
    let checker = if strict { "exact" } else { prob.checker.as_str() };
    let reason = res.reason.as_str();

    if reason == "sandbox-unavailable" {
        return Err(SandboxUnavailable(
            "network isolation unavailable; refusing to run (not a verdict)".into(),
        ));
    }
    if reason == "timeout" {
        return Ok(TestJudgement {
            verdict: "TLE".into(),
            wall_s: wall,
            cpu_s: cpu,
            peak_mb: mem,
            detail: String::new(),
            actual_stdout: actual,
        });
    }
    if reason == "ole" {
        return Ok(TestJudgement {
            verdict: "OLE".into(),
            wall_s: wall,
            cpu_s: cpu,
            peak_mb: mem,
            detail: format!("stdout > {}MB", OUTPUT_LIMIT_BYTES / (1024 * 1024)),
            actual_stdout: actual,
        });
    }
    if reason == "oom" {
        let tail = if verbose && diag {
            tail_chars(&res.stderr, 500)
        } else {
            String::new()
        };
        return Ok(TestJudgement {
            verdict: "MLE".into(),
            wall_s: wall,
            cpu_s: cpu,
            peak_mb: mem,
            detail: if tail.is_empty() {
                "killed (likely OOM)".into()
            } else {
                tail
            },
            actual_stdout: actual,
        });
    }
    if reason == "sigkill" {
        if wall >= prob.time_limit * 0.9 {
            return Ok(TestJudgement {
                verdict: "TLE".into(),
                wall_s: wall,
                cpu_s: cpu,
                peak_mb: mem,
                detail: String::new(),
                actual_stdout: actual,
            });
        }
        let tail = if verbose && diag {
            tail_chars(&res.stderr, 500)
        } else {
            String::new()
        };
        return Ok(TestJudgement {
            verdict: "MLE".into(),
            wall_s: wall,
            cpu_s: cpu,
            peak_mb: mem,
            detail: if tail.is_empty() {
                "killed (likely OOM)".into()
            } else {
                tail
            },
            actual_stdout: actual,
        });
    }
    if over_memory_limit(prob.memory_limit, mem, lang) {
        return Ok(TestJudgement {
            verdict: "MLE".into(),
            wall_s: wall,
            cpu_s: cpu,
            peak_mb: mem,
            detail: format!(
                "peak {:.1}MB > limit {:.0}MB{}",
                mem,
                mem_limit_mb(prob.memory_limit, lang),
                memory_note(prob.memory_limit, lang)
            ),
            actual_stdout: actual,
        });
    }
    if let Some(sig) = reason.strip_prefix("signal:") {
        let hint = SIGNAL_HINTS
            .iter()
            .find(|(k, _)| *k == sig)
            .map(|(_, v)| *v)
            .unwrap_or(sig);
        let tail = if diag {
            tail_chars(&res.stderr, 2000)
        } else {
            String::new()
        };
        let detail = if tail.trim().is_empty() {
            hint.to_string()
        } else {
            format!("{}\n{}", hint, tail)
        };
        return Ok(TestJudgement {
            verdict: "RE".into(),
            wall_s: wall,
            cpu_s: cpu,
            peak_mb: mem,
            detail,
            actual_stdout: actual,
        });
    }
    if reason == "spawn-fail" {
        return Err(SandboxUnavailable(
            "execution environment unavailable (not a verdict)".into(),
        ));
    }
    if let Some(rc) = res.returncode {
        if rc != 0 {
            if res.stderr.contains("MemoryError") || res.stderr.contains("bad_alloc") {
                return Ok(TestJudgement {
                    verdict: "MLE".into(),
                    wall_s: wall,
                    cpu_s: cpu,
                    peak_mb: mem,
                    detail: if diag {
                        tail_chars(&res.stderr, 2000)
                    } else {
                        "memory limit exceeded".into()
                    },
                    actual_stdout: actual,
                });
            }
            let detail = if diag && !res.stderr.is_empty() {
                tail_chars(&res.stderr, 2000)
            } else {
                format!("exit code {}", rc)
            };
            return Ok(TestJudgement {
                verdict: "RE".into(),
                wall_s: wall,
                cpu_s: cpu,
                peak_mb: mem,
                detail,
                actual_stdout: actual,
            });
        }
    }

    let ok = run_checker(checker, &tc.expected, &res.stdout, prob.tolerance);
    let extra = if verbose && diag && !res.stderr.is_empty() {
        tail_chars(&res.stderr, 1000)
    } else {
        String::new()
    };
    if ok {
        Ok(TestJudgement {
            verdict: "AC".into(),
            wall_s: wall,
            cpu_s: cpu,
            peak_mb: mem,
            detail: extra,
            actual_stdout: String::new(),
        })
    } else {
        Ok(TestJudgement {
            verdict: "WA".into(),
            wall_s: wall,
            cpu_s: cpu,
            peak_mb: mem,
            detail: extra,
            actual_stdout: res.stdout,
        })
    }
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        s.chars().skip(count - max_chars).collect()
    }
}

fn head_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn run_submission(
    prob: &Problem,
    ext: &str,
    source: &str,
    reveal: &str,
    settings: &HostSettings,
) -> Value {
    if prob.tests.is_empty() {
        return json!({"error": "problem store unavailable (no tests)"});
    }
    let samples = prob.sample_names();
    let practice = reveal == REVEAL_PRACTICE;
    let executed_tests_hash = tests_hash(prob);
    let (_, eff_mem, limits) = effective_limits(Some(prob), prob.time_limit, prob.memory_limit, settings);
    let mut capped = prob.clone();
    capped.memory_limit = eff_mem;

    let scope = SandboxScope::new();
    let Ok(tmp) = tempfile::Builder::new().prefix("websub_").tempdir() else {
        return json!({"error": "execution environment unavailable"});
    };
    let workdir = tmp.path();
    let src = workdir.join(format!("solution{}", ext));
    if fs::write(&src, source).is_err() {
        return json!({"error": "execution environment unavailable"});
    }
    if prepare_workspace(workdir, Some(&src), Some(&scope)).is_err() {
        return json!({"error": "execution environment unavailable"});
    }

    let (cmd, _disp, warnings) = match prepare_command(&src, workdir, Some(&scope)) {
        Ok(v) => v,
        Err(GraderError::Sandbox(_)) => {
            return json!({"error": "execution environment unavailable"});
        }
        Err(GraderError::Compile(e)) => {
            return json!({
                "problem": prob.pid,
                "verdict": "CE",
                "accepted": false,
                "passed": 0,
                "total": prob.tests.len(),
                "score": 0,
                "counts": {"CE": prob.tests.len()},
                "compile_error": sanitize_compile_error(&e.0),
                "limits": limits,
                "memory_capped": limits["capped"],
                "checker": prob.checker,
                "results": [],
                "samples": samples.len(),
                "tests_hash": executed_tests_hash,
                "grader_version": GRADER_VERSION,
            });
        }
        Err(GraderError::Other(e)) => {
            return json!({"error": sanitize_compile_error(&e.to_string())});
        }
    };

    let lang = Language::from_ext(ext);
    let sample_tests: Vec<&TestCase> = prob
        .tests
        .iter()
        .filter(|tc| samples.contains(&tc.name))
        .collect();
    let hidden_tests: Vec<&TestCase> = prob
        .tests
        .iter()
        .filter(|tc| !samples.contains(&tc.name))
        .collect();

    let mut raw_results: Vec<Value> = Vec::with_capacity(prob.tests.len());
    for stage in [sample_tests, hidden_tests] {
        if settings.judge_jobs <= 1 || stage.len() <= 1 {
            for tc in stage {
                let diag = (samples.contains(&tc.name) || practice) && reveal != REVEAL_NONE;
                let j = match judge_test(
                    &cmd,
                    tc,
                    &capped,
                    false,
                    false,
                    lang,
                    diag,
                    practice,
                    Some(&scope),
                ) {
                    Ok(j) => j,
                    Err(_) => return json!({"error": "execution environment unavailable"}),
                };
                raw_results.push(build_result_item(tc, &j, samples.contains(&tc.name), practice, reveal));
            }
        } else {
            let chunk_res: Vec<std::result::Result<Value, ()>> = std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(stage.len());
                let sem = Arc::new(Mutex::new(settings.judge_jobs));
                for tc in stage {
                    let cmd_ref = &cmd;
                    let capped_ref = &capped;
                    let scope_ref = &scope;
                    let samples_ref = &samples;
                    let sem_ref = Arc::clone(&sem);
                    handles.push(s.spawn(move || {
                        loop {
                            {
                                let mut avail = sem_ref.lock().unwrap();
                                if *avail > 0 {
                                    *avail -= 1;
                                    break;
                                }
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        let diag = (samples_ref.contains(&tc.name) || practice)
                            && reveal != REVEAL_NONE;
                        let out = judge_test(
                            cmd_ref,
                            tc,
                            capped_ref,
                            false,
                            false,
                            lang,
                            diag,
                            practice,
                            Some(scope_ref),
                        );
                        *sem_ref.lock().unwrap() += 1;
                        match out {
                            Ok(j) => Ok(build_result_item(
                                tc,
                                &j,
                                samples_ref.contains(&tc.name),
                                practice,
                                reveal,
                            )),
                            Err(_) => Err(()),
                        }
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or(Err(())))
                    .collect()
            });
            for r in chunk_res {
                match r {
                    Ok(v) => raw_results.push(v),
                    Err(()) => return json!({"error": "execution environment unavailable"}),
                }
            }
        }
    }

    let order: HashMap<&str, usize> = prob
        .tests
        .iter()
        .enumerate()
        .map(|(i, tc)| (tc.name.as_str(), i))
        .collect();
    raw_results.sort_by_key(|item| {
        item.get("test")
            .and_then(|v| v.as_str())
            .and_then(|name| order.get(name))
            .copied()
            .unwrap_or(usize::MAX)
    });

    let passed = raw_results
        .iter()
        .filter(|r| r.get("verdict").and_then(|v| v.as_str()) == Some("AC"))
        .count();
    let total = prob.tests.len();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in &raw_results {
        if let Some(v) = r.get("verdict").and_then(|v| v.as_str()) {
            *counts.entry(v.to_string()).or_insert(0) += 1;
        }
    }
    let score = if total > 0 { (100 * passed) / total } else { 0 };
    let redacted = redact_results(&raw_results, reveal);

    json!({
        "problem": prob.pid,
        "accepted": passed == total,
        "verdict": if passed == total { "AC" } else { "REJECTED" },
        "passed": passed,
        "total": total,
        "score": score,
        "counts": counts,
        "build_warnings": head_chars(&warnings, 2000),
        "compile_error": "",
        "limits": limits,
        "memory_capped": limits["capped"],
        "checker": prob.checker,
        "results": redacted,
        "samples": samples.len(),
        "tests_hash": executed_tests_hash,
        "grader_version": GRADER_VERSION,
    })
}

fn build_result_item(
    tc: &TestCase,
    j: &TestJudgement,
    is_public: bool,
    practice: bool,
    reveal: &str,
) -> Value {
    let mut map = Map::new();
    map.insert("test".into(), Value::String(tc.name.clone()));
    map.insert("verdict".into(), Value::String(j.verdict.clone()));
    map.insert("wall_s".into(), json!(round_n(j.wall_s, 4)));
    map.insert("cpu_s".into(), json!(round_n(j.cpu_s, 4)));
    map.insert("peak_mb".into(), json!(round_n(j.peak_mb, 2)));
    map.insert("public".into(), Value::Bool(is_public));

    if j.verdict == "WA"
        || (j.verdict != "AC" && (is_public || practice) && reveal != REVEAL_NONE)
    {
        if j.verdict == "WA" {
            let diff = plain_text(&show_diff(&tc.expected, &j.actual_stdout, 20));
            map.insert("diff".into(), Value::String(head_chars(&diff, DETAIL_HEAD)));
        }
        map.insert("input".into(), Value::String(head_chars(&tc.input, 2000)));
        map.insert(
            "expected".into(),
            Value::String(head_chars(&tc.expected, 2000)),
        );
        map.insert(
            "actual".into(),
            Value::String(head_chars(&j.actual_stdout, 2000)),
        );
    }
    if practice && matches!(j.verdict.as_str(), "WA" | "RE" | "TLE" | "MLE" | "OLE") {
        map.insert("practice_feedback".into(), Value::Bool(true));
    }
    if !j.detail.is_empty() {
        map.insert(
            "detail".into(),
            Value::String(head_chars(&j.detail, DETAIL_HEAD)),
        );
    }
    Value::Object(map)
}

pub fn run_playground(
    prob: Option<&Problem>,
    ext: &str,
    source: &str,
    stdin_data: &str,
    time_limit: f64,
    memory_mb: i64,
    settings: &HostSettings,
) -> Value {
    let scope = SandboxScope::new();
    let Ok(tmp) = tempfile::Builder::new().prefix("webrun_").tempdir() else {
        return json!({"error": "execution environment unavailable"});
    };
    let workdir = tmp.path();
    let src = workdir.join(format!("solution{}", ext));
    if fs::write(&src, source).is_err() {
        return json!({"error": "execution environment unavailable"});
    }
    let started = Instant::now();
    if prepare_workspace(workdir, Some(&src), Some(&scope)).is_err() {
        return json!({"error": "execution environment unavailable"});
    }
    let (_tl, eff_mem, limits) = effective_limits(prob, time_limit, memory_mb, settings);

    let (cmd, _disp, warnings) = match prepare_command(&src, workdir, Some(&scope)) {
        Ok(v) => v,
        Err(GraderError::Sandbox(_)) => {
            return json!({"error": "execution environment unavailable"});
        }
        Err(GraderError::Compile(e)) => {
            return json!({
                "verdict": "CE",
                "stdout": "",
                "stderr": sanitize_compile_error(&e.0),
                "wall_s": round_n(started.elapsed().as_secs_f64(), 4),
                "cpu_s": 0.0,
                "peak_mb": 0.0,
                "reason": "compile-error",
                "build_warnings": "",
                "limits": limits,
                "memory_capped": memory_mb > settings.memory_cap_mb,
            });
        }
        Err(GraderError::Other(e)) => {
            return json!({"error": sanitize_compile_error(&e.to_string())});
        }
    };

    let lang = Language::from_ext(ext);
    let res = run_one(&cmd, stdin_data, time_limit, eff_mem, lang, Some(&scope));
    let reason = res.reason.as_str();
    if matches!(reason, "sandbox-unavailable" | "spawn-fail") {
        return json!({"error": "execution environment unavailable"});
    }
    let verdict = if reason == "timeout" {
        "TLE"
    } else if reason == "ole" {
        "OLE"
    } else if matches!(reason, "oom" | "sigkill") || over_memory_limit(eff_mem, res.peak_mb, lang) {
        "MLE"
    } else if reason.starts_with("signal:") || res.returncode.unwrap_or(0) != 0 {
        "RE"
    } else {
        "OK"
    };
    let truncated = res.stdout.len() > RUN_OUTPUT_MAX;
    json!({
        "verdict": verdict,
        "reason": reason,
        "stdout": head_chars(&res.stdout, RUN_OUTPUT_MAX),
        "stderr": head_chars(&res.stderr, RUN_OUTPUT_MAX),
        "truncated": truncated,
        "wall_s": round_n(res.wall_s, 4),
        "cpu_s": round_n(res.cpu_s, 4),
        "peak_mb": round_n(res.peak_mb, 2),
        "build_warnings": head_chars(&warnings, 2000),
        "limits": limits,
        "memory_capped": limits["capped"],
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct IsolatedJobRequest {
    pub kind: String,
    pub payload: Value,
}

/// Execute a credential-free `newbie-grader --job` subprocess under `JobResources`.
pub fn run_isolated_sync(kind: &str, payload: &Value, timeout_s: f64) -> Result<Value> {
    if !matches!(kind, "submission" | "playground") {
        bail!("unknown judge job kind");
    }
    if timeout_s <= 0.0 {
        bail!("judge job deadline exceeded");
    }
    let boundary = JobResources::acquire()?;
    let mut env = judge_env(
        boundary
            .as_ref()
            .and_then(|b| b.workspace_path())
            .map(|p| p.to_str().unwrap_or("/tmp")),
        None,
    )?;
    env.insert("GRADER_RUNNER_CHILD".into(), "1".into());
    env.insert("GRADER_ROLE".into(), "combined".into());
    env.insert("GRADER_QUEUE_MODE".into(), "local".into());
    env.insert("PYTHONUTF8".into(), "1".into());
    if let Ok(dir) = std::env::var("GRADER_SANDBOX_IDENTITY_DIR") {
        if !dir.is_empty() {
            env.insert("GRADER_SANDBOX_IDENTITY_DIR".into(), dir);
        }
    }
    if let Ok(pch) = std::env::var("GRADER_CXX_PCH_DIR") {
        if !pch.is_empty() {
            env.insert("GRADER_CXX_PCH_DIR".into(), pch);
        }
    }
    if let Ok(py) = std::env::var("GRADER_PYTHON") {
        if !py.is_empty() {
            env.insert("GRADER_PYTHON".into(), py);
        }
    }

    let exe = grader_exe().context("newbie-grader binary not found")?;
    let msg = serde_json::to_string(&json!({
        "kind": kind,
        "payload": payload,
    }))?;

    let res = run_bounded(
        &[exe.to_string_lossy().into_owned(), "--job".into()],
        &msg,
        timeout_s,
        8 * 1024 * 1024,
        &env,
        None,
        SandboxMode::None,
        boundary.as_ref(),
        None,
    )?;

    if res.reason == "timeout" {
        bail!("judge job deadline exceeded");
    }
    if !res.reason.is_empty() {
        bail!("judge job failed: {}", res.reason);
    }
    if res.returncode != Some(0) {
        bail!(
            "judge subprocess exited unsuccessfully ({:?}): {}",
            res.returncode,
            head_chars(&res.stderr, 500)
        );
    }
    let parsed: Value = serde_json::from_str(&res.stdout).context("invalid judge subprocess result")?;
    if !parsed.is_object() {
        bail!("result must be an object");
    }
    Ok(parsed)
}

pub fn job_entrypoint(problems_dir: &Path) -> Result<i32> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let msg: IsolatedJobRequest = serde_json::from_str(&input)?;
    let payload = &msg.payload;

    let mem_cap = payload
        .get("memory_cap_mb")
        .and_then(|v| v.as_i64())
        .unwrap_or(256)
        .max(1);
    let judge_jobs = payload
        .get("judge_jobs")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as usize;
    let settings = HostSettings {
        memory_cap_mb: mem_cap,
        judge_jobs,
        cpu_quota: newbie_core::cpu_quota(),
        ram_mb: newbie_core::ram_limit_mb(),
    };
    unsafe {
        std::env::set_var("GRADER_COMPILE_MEMORY_MB", mem_cap.max(256).to_string());
    }

    let prob: Option<Problem> = if let Some(pdata) = payload.get("problem_data") {
        if !pdata.is_null() {
            Some(serde_json::from_value(pdata.clone())?)
        } else {
            None
        }
    } else if let Some(pid) = payload.get("problem").and_then(|v| v.as_str()) {
        if !pid.is_empty() {
            Some(crate::loader::load_problem(problems_dir, pid)?)
        } else {
            None
        }
    } else {
        None
    };

    let ext = payload
        .get("ext")
        .and_then(|v| v.as_str())
        .context("missing ext")?;
    let source = payload
        .get("source")
        .and_then(|v| v.as_str())
        .context("missing source")?;

    let result = if msg.kind == "submission" {
        let p = prob.as_ref().context("submission requires a problem")?;
        let reveal = payload
            .get("reveal")
            .and_then(|v| v.as_str())
            .unwrap_or("samples");
        run_submission(p, ext, source, reveal, &settings)
    } else {
        let stdin_data = payload
            .get("stdin_data")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let tl = payload
            .get("time_limit")
            .and_then(|v| v.as_f64())
            .unwrap_or(2.0);
        let ml = payload
            .get("memory_mb")
            .and_then(|v| v.as_i64())
            .unwrap_or(256);
        run_playground(prob.as_ref(), ext, source, stdin_data, tl, ml, &settings)
    };

    println!("{}", serde_json::to_string(&result)?);
    Ok(0)
}

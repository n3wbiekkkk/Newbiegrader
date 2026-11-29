use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use tempfile::TempDir;
#[cfg(target_os = "linux")]
use uuid::Uuid;

pub const UID_FIRST: u32 = 1_000_000;
pub const UID_LAST: u32 = 2_147_483_647;
pub const MIB: u64 = 1024 * 1024;

pub const SANDBOX_REFUSED_RC: i32 = 126;
pub const SANDBOX_REFUSED_MARKER: &str = "GRADER_REQUIRE_NETNS";
pub const PRIVILEGE_REFUSED_RC: i32 = 125;
pub const PRIVILEGE_REFUSED_MARKER: &str = "GRADER_PRIVILEGE_DROP_FAILED";

#[derive(Debug, Clone)]
pub struct JobIdentity {
    pub uid: u32,
    pub gid: u32,
    pub workspace: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct SandboxScope {
    inner: Arc<Mutex<Option<JobIdentity>>>,
}

impl SandboxScope {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_identity(uid: u32, gid: u32, workspace: String) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Some(JobIdentity {
                uid,
                gid,
                workspace: Some(workspace),
            }))),
        }
    }

    pub fn get_or_allocate(&self) -> Result<Option<(u32, u32)>> {
        if !is_linux_root() {
            return Ok(None);
        }
        let mut guard = self.inner.lock().expect("sandbox lock poisoned");
        if let Some(ref id) = *guard {
            return Ok(Some((id.uid, id.gid)));
        }
        let (uid, gid) = allocate_uid()?;
        *guard = Some(JobIdentity {
            uid,
            gid,
            workspace: None,
        });
        Ok(Some((uid, gid)))
    }

    pub fn get(&self) -> Option<JobIdentity> {
        self.inner.lock().expect("sandbox lock poisoned").clone()
    }

    pub fn launch_environment(&self, workspace: Option<&str>) -> Result<BTreeMap<String, String>> {
        let mut env = BTreeMap::new();
        let guard = self.inner.lock().expect("sandbox lock poisoned");
        let Some(ref id) = *guard else {
            return Ok(env);
        };
        let Some(ws) = workspace else {
            bail!("job launch requires its workspace");
        };
        if !Path::new(ws).is_absolute() {
            bail!("job launch requires its workspace");
        }
        env.insert("GRADER_JOB_UID".into(), id.uid.to_string());
        env.insert("GRADER_JOB_GID".into(), id.gid.to_string());
        env.insert("GRADER_JOB_WORKSPACE".into(), ws.to_string());
        Ok(env)
    }
}

pub fn is_linux_root() -> bool {
    #[cfg(target_os = "linux")]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub fn load_launch_identity_from_env() -> Result<Option<JobIdentity>> {
    let uid_v = std::env::var("GRADER_JOB_UID").ok();
    let gid_v = std::env::var("GRADER_JOB_GID").ok();
    let ws_v = std::env::var("GRADER_JOB_WORKSPACE").ok();
    unsafe {
        std::env::remove_var("GRADER_JOB_UID");
        std::env::remove_var("GRADER_JOB_GID");
        std::env::remove_var("GRADER_JOB_WORKSPACE");
    }
    if uid_v.is_none() && gid_v.is_none() && ws_v.is_none() {
        return Ok(None);
    }
    let uid: u32 = uid_v
        .context("missing GRADER_JOB_UID")?
        .parse()
        .context("invalid GRADER_JOB_UID")?;
    let gid: u32 = gid_v
        .context("missing GRADER_JOB_GID")?
        .parse()
        .context("invalid GRADER_JOB_GID")?;
    let ws = ws_v.context("missing GRADER_JOB_WORKSPACE")?;
    if !(UID_FIRST..=UID_LAST).contains(&uid) || uid != gid || !Path::new(&ws).is_absolute() {
        bail!("invalid sandbox launch identity");
    }
    Ok(Some(JobIdentity {
        uid,
        gid,
        workspace: Some(ws),
    }))
}

pub fn sandbox_identity(scope: Option<&SandboxScope>) -> Result<(u32, u32)> {
    if let Some(s) = scope {
        if let Some(pair) = s.get_or_allocate()? {
            return Ok(pair);
        }
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let nobody = CString::new("nobody").unwrap();
        let nogroup = CString::new("nogroup").unwrap();
        let uid = unsafe {
            let pw = libc::getpwnam(nobody.as_ptr());
            if pw.is_null() {
                65534
            } else {
                (*pw).pw_uid
            }
        };
        let gid = unsafe {
            let gr = libc::getgrnam(nogroup.as_ptr());
            if gr.is_null() {
                65534
            } else {
                (*gr).gr_gid
            }
        };
        if uid == 0 || gid == 0 {
            bail!("sandbox identity must be unprivileged");
        }
        Ok((uid, gid))
    }
    #[cfg(not(unix))]
    {
        Ok((65534, 65534))
    }
}

#[cfg(unix)]
fn state_directory() -> Result<std::os::fd::RawFd> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let raw = std::env::var("GRADER_SANDBOX_IDENTITY_DIR")
        .unwrap_or_else(|_| "/var/lib/newbiegrader/sandbox-identities".to_string());
    let path = Path::new(&raw);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || path == Path::new("/")
    {
        bail!("identity state needs an absolute private directory");
    }
    let root_c = CString::new("/").unwrap();
    let mut fd = unsafe { libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    for comp in path.components() {
        let std::path::Component::Normal(part) = comp else {
            continue;
        };
        let Ok(c_part) = CString::new(part.as_bytes()) else {
            unsafe { libc::close(fd) };
            bail!("invalid directory component");
        };
        unsafe {
            if libc::mkdirat(fd, c_part.as_ptr(), 0o700) != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    libc::close(fd);
                    return Err(err.into());
                }
            }
            let child = libc::openat(
                fd,
                c_part.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            );
            libc::close(fd);
            if child < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            fd = child;
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0 {
                let err = std::io::Error::last_os_error();
                libc::close(fd);
                return Err(err.into());
            }
            let mode = st.st_mode as u32;
            if st.st_uid != 0 || ((mode & 0o022) != 0 && (mode & (libc::S_ISVTX as u32)) == 0) {
                libc::close(fd);
                bail!("identity state ancestor is not root-controlled");
            }
        }
    }
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err.into());
        }
        if (st.st_mode as u32 & 0o7777) != 0o700 {
            libc::close(fd);
            bail!("identity state directory must be root-only");
        }
    }
    Ok(fd)
}

#[cfg(unix)]
fn allocate_uid() -> Result<(u32, u32)> {
    use std::ffi::CString;
    let dir_fd = state_directory()?;
    let mut file_fd: libc::c_int = -1;
    let res = (|| -> Result<(u32, u32)> {
        unsafe {
            if libc::flock(dir_fd, libc::LOCK_EX) != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        let name = CString::new("allocated-uids").unwrap();
        let flags = libc::O_RDWR | libc::O_APPEND | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let mut created = false;
        file_fd = unsafe {
            libc::openat(
                dir_fd,
                name.as_ptr(),
                flags | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
        };
        if file_fd >= 0 {
            created = true;
        } else {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(err.into());
            }
            file_fd = unsafe { libc::openat(dir_fd, name.as_ptr(), flags) };
            if file_fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(file_fd, &mut st) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_uid != 0
            || st.st_nlink != 1
            || (st.st_mode as u32 & 0o7777) != 0o600
        {
            bail!("unsafe identity allocation ledger");
        }

        let mut candidate = if st.st_size > 0 {
            let start = (st.st_size - 64).max(0);
            unsafe {
                if libc::lseek(file_fd, start, libc::SEEK_SET) < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            let mut buf = [0u8; 64];
            let n = unsafe { libc::read(file_fd, buf.as_mut_ptr() as *mut libc::c_void, 64) };
            if n <= 0 {
                bail!("cannot read identity allocation ledger");
            }
            let slice = &buf[..n as usize];
            if !slice.ends_with(b"\n") {
                bail!("incomplete identity allocation ledger");
            }
            let text = std::str::from_utf8(slice).context("invalid utf8 in identity ledger")?;
            let last = text
                .lines()
                .last()
                .context("empty identity allocation ledger")?;
            let prev: u32 = last.parse().context("invalid uid in identity ledger")?;
            if !(UID_FIRST..=UID_LAST).contains(&prev) {
                bail!("invalid identity allocation ledger");
            }
            prev + 1
        } else if created {
            UID_FIRST
        } else {
            bail!("empty existing identity ledger; refusing UID reuse");
        };

        while candidate <= UID_LAST {
            let has_pw = unsafe { !libc::getpwuid(candidate).is_null() };
            let has_gr = unsafe { !libc::getgrgid(candidate).is_null() };
            if !has_pw && !has_gr {
                break;
            }
            candidate += 1;
        }
        if candidate > UID_LAST {
            bail!("sandbox identity range exhausted");
        }

        let line = format!("{}\n", candidate);
        let bytes = line.as_bytes();
        let mut offset = 0;
        while offset < bytes.len() {
            let written = unsafe {
                libc::write(
                    file_fd,
                    bytes[offset..].as_ptr() as *const libc::c_void,
                    bytes.len() - offset,
                )
            };
            if written <= 0 {
                bail!("cannot reserve sandbox identity");
            }
            offset += written as usize;
        }
        unsafe {
            libc::fsync(file_fd);
            libc::fsync(dir_fd);
        }
        Ok((candidate, candidate))
    })();

    unsafe {
        if file_fd >= 0 {
            libc::close(file_fd);
        }
        libc::close(dir_fd);
    }
    res
}

#[cfg(not(unix))]
fn allocate_uid() -> Result<(u32, u32)> {
    bail!("UID allocation requires Unix");
}

pub fn netns_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        // Probe inside a child process using `unshare(CLONE_NEWNET)` so this process
        // network stack is untouched.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return false;
        }
        if pid == 0 {
            let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) };
            unsafe { libc::_exit(if rc == 0 { 0 } else { 1 }) };
        }
        let mut status: libc::c_int = 0;
        let _ = unsafe { libc::waitpid(pid, &mut status, 0) };
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub fn prepare_workspace(workdir: &Path, src: Option<&Path>, scope: Option<&SandboxScope>) -> Result<()> {
    #[cfg(target_os = "linux")]
    if is_linux_root() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let (uid, gid) = sandbox_identity(scope)?;
        let c_dir = CString::new(workdir.as_os_str().as_bytes())?;
        let dir_fd = unsafe {
            libc::open(
                c_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
        };
        if dir_fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let res = (|| -> Result<()> {
            if let Some(src_path) = src {
                let name = src_path
                    .file_name()
                    .context("source file has no name")?;
                let c_name = CString::new(name.as_bytes())?;
                let sfd = unsafe {
                    libc::openat(dir_fd, c_name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW)
                };
                if sfd < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                unsafe {
                    let rc1 = libc::fchown(sfd, uid, gid);
                    let rc2 = libc::fchmod(sfd, 0o600);
                    libc::close(sfd);
                    if rc1 != 0 || rc2 != 0 {
                        return Err(std::io::Error::last_os_error().into());
                    }
                }
            }
            unsafe {
                if libc::fchmod(dir_fd, 0o700) != 0 || libc::fchown(dir_fd, uid, gid) != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            Ok(())
        })();
        unsafe { libc::close(dir_fd) };
        return res;
    }

    #[cfg(unix)]
    {
        let _ = scope;
        use std::os::unix::fs::PermissionsExt;
        if let Some(src_path) = src {
            fs::set_permissions(workdir, fs::Permissions::from_mode(0o755))?;
            fs::set_permissions(src_path, fs::Permissions::from_mode(0o644))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (workdir, src, scope);
    }
    Ok(())
}

// ---------- Linux cgroup v2 JobResources ----------

static JOB_LOCK: OnceLock<Mutex<bool>> = OnceLock::new();
static POISONED: OnceLock<Mutex<bool>> = OnceLock::new();

fn job_lock() -> &'static Mutex<bool> {
    JOB_LOCK.get_or_init(|| Mutex::new(false))
}

fn poisoned_flag() -> &'static Mutex<bool> {
    POISONED.get_or_init(|| Mutex::new(false))
}

pub fn job_cgroup_required() -> Result<bool> {
    let val = std::env::var("GRADER_REQUIRE_JOB_CGROUP").unwrap_or_else(|_| "0".into());
    match val.as_str() {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => bail!("GRADER_REQUIRE_JOB_CGROUP must be 0 or 1"),
    }
}

pub fn assert_healthy() -> Result<()> {
    if job_cgroup_required()? && *poisoned_flag().lock().unwrap() {
        bail!("resource cleanup failed; worker must stop");
    }
    Ok(())
}

pub struct JobResources {
    pub group: PathBuf,
    pub workspace_dir: Option<TempDir>,
    active: bool,
}

impl JobResources {
    pub fn acquire() -> Result<Option<Self>> {
        if !job_cgroup_required()? {
            return Ok(None);
        }
        {
            let mut active = job_lock().lock().unwrap();
            if *active {
                bail!("single-job workspace boundary is already occupied");
            }
            *active = true;
        }
        match Self::create_inner() {
            Ok(jr) => Ok(Some(jr)),
            Err(e) => {
                *job_lock().lock().unwrap() = false;
                Err(e)
            }
        }
    }

    pub fn workspace_path(&self) -> Option<&Path> {
        self.workspace_dir.as_ref().map(|d| d.path())
    }

    #[cfg(not(target_os = "linux"))]
    fn create_inner() -> Result<Self> {
        bail!("job cgroups require a trusted Linux/root supervisor");
    }

    #[cfg(target_os = "linux")]
    fn create_inner() -> Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if !is_linux_root() {
            bail!("job cgroups require a trusted Linux/root supervisor");
        }
        if *poisoned_flag().lock().unwrap() {
            bail!("previous resource cleanup failed; restart worker");
        }
        let status = fs::read_to_string("/proc/self/status")?;
        let eff_hex = status
            .lines()
            .find_map(|l| l.strip_prefix("CapEff:"))
            .map(|s| s.trim())
            .context("missing CapEff")?;
        let eff = u64::from_str_radix(eff_hex, 16)?;
        if (eff & 0xeb) != 0xeb {
            bail!("supervisor lacks required privilege-drop/cleanup capabilities");
        }

        let root_str = std::env::var("GRADER_JOB_CGROUP_ROOT").unwrap_or_default();
        let ws_str = std::env::var("GRADER_WORKSPACE_ROOT").unwrap_or_default();
        let root = PathBuf::from(&root_str);
        let ws_root = PathBuf::from(&ws_str);

        verify_private_directory(&root)?;
        let rel = root
            .strip_prefix("/sys/fs/cgroup")
            .context("delegation is outside the cgroup v2 hierarchy")?;
        let expected_cg = format!("/{}/manager", rel.display());
        if root == Path::new("/sys/fs/cgroup") || current_cgroup("self")? != expected_cg {
            bail!("supervisor is not in the configured delegated manager subgroup");
        }
        verify_tmpfs_workspace(&ws_root)?;

        // Enable delegated controllers if needed
        let ctrls = fs::read_to_string(root.join("cgroup.controllers"))?;
        for needed in ["cpu", "memory", "pids"] {
            if !ctrls.split_whitespace().any(|c| c == needed) {
                bail!("required delegated controllers unavailable");
            }
        }
        let _ = write_cgroup_file(&root.join("cgroup.subtree_control"), "+cpu +memory +pids");
        let sub_ctrls = fs::read_to_string(root.join("cgroup.subtree_control"))?;
        for needed in ["cpu", "memory", "pids"] {
            if !sub_ctrls.split_whitespace().any(|c| c == needed) {
                bail!("delegated controllers did not become active");
            }
        }

        // Reap stale job-* groups
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("job-") && name.len() == 36 {
                    let _ = empty_group(&entry.path());
                }
            }
        }

        let group = root.join(format!("job-{}", Uuid::new_v4().simple()));
        fs::create_dir(&group)?;
        fs::set_permissions(&group, fs::Permissions::from_mode(0o700))?;

        let mem_mb = env_number("GRADER_JOB_MEMORY_MB", 640, 32)?;
        let pids = env_number("GRADER_JOB_PIDS", 64, 8)?;
        let cpu_us = env_number("GRADER_JOB_CPU_QUOTA_US", 100_000, 1000)?;
        let controls = [
            ("memory.max", format!("{}", mem_mb * MIB)),
            ("memory.swap.max", "0".to_string()),
            ("memory.oom.group", "1".to_string()),
            ("pids.max", format!("{}", pids)),
            ("cpu.max", format!("{} 100000", cpu_us)),
        ];
        for (name, val) in controls {
            let p = group.join(name);
            write_cgroup_file(&p, &val)?;
            let readback = fs::read_to_string(&p)?.trim().to_string();
            if readback != val {
                bail!("job resource control readback failed for {}", name);
            }
        }

        let workspace_dir = tempfile::Builder::new()
            .prefix("job-")
            .tempdir_in(&ws_root)?;
        fs::set_permissions(workspace_dir.path(), fs::Permissions::from_mode(0o755))?;
        let _ = workspace_dir.path().metadata()?.uid();

        Ok(Self {
            group,
            workspace_dir: Some(workspace_dir),
            active: true,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn attach(&self, pid: u32) -> Result<()> {
        write_cgroup_file(&self.group.join("cgroup.procs"), &pid.to_string())?;
        let rel = self
            .group
            .strip_prefix("/sys/fs/cgroup")
            .context("invalid cgroup path")?;
        let expected = format!("/{}", rel.display());
        if current_cgroup(&pid.to_string())? != expected {
            bail!("blocked job supervisor was not attached");
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn attach(&self, _pid: u32) -> Result<()> {
        Ok(())
    }

    fn close_inner(&mut self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            if self.group.exists() {
                empty_group(&self.group)?;
            }
            if let Some(dir) = self.workspace_dir.take() {
                dir.close()?;
            }
        }
        Ok(())
    }
}

impl Drop for JobResources {
    fn drop(&mut self) {
        if self.active {
            if self.close_inner().is_err() {
                *poisoned_flag().lock().unwrap() = true;
            }
            *job_lock().lock().unwrap() = false;
            self.active = false;
        }
    }
}

#[cfg(target_os = "linux")]
fn env_number(name: &str, default: u64, minimum: u64) -> Result<u64> {
    let val: u64 = match std::env::var(name) {
        Ok(s) => s.parse().context("invalid job resource configuration")?,
        Err(_) => default,
    };
    if val < minimum {
        bail!("job resource limit is too small");
    }
    Ok(val)
}

#[cfg(target_os = "linux")]
fn write_cgroup_file(path: &Path, value: &str) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let bytes = value.as_bytes();
    let written = unsafe { libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len()) };
    unsafe { libc::close(fd) };
    if written != bytes.len() as isize {
        bail!("incomplete resource control write");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn current_cgroup(pid: &str) -> Result<String> {
    let raw = fs::read_to_string(format!("/proc/{}/cgroup", pid))?;
    raw.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(|s| s.trim().to_string())
        .context("missing cgroup v2 membership")
}

#[cfg(target_os = "linux")]
fn verify_private_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !path.is_absolute() || fs::canonicalize(path)? != path {
        bail!("resource paths must be canonical absolute directories");
    }
    for anc in path.ancestors() {
        let meta = fs::metadata(anc)?;
        if meta.uid() != 0 || (meta.mode() & 0o022) != 0 {
            bail!("resource directory is not root-controlled");
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn verify_tmpfs_workspace(root: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    verify_private_directory(root)?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    let root_str = root.to_string_lossy();
    let mut found = false;
    for line in mountinfo.lines() {
        if let Some((left, right)) = line.split_once(" - ") {
            let lparts: Vec<&str> = left.split_whitespace().collect();
            let rparts: Vec<&str> = right.split_whitespace().collect();
            if lparts.get(4) == Some(&root_str.as_ref()) && rparts.first() == Some(&"tmpfs") {
                found = true;
                break;
            }
        }
    }
    let c_root = CString::new(root.as_os_str().as_bytes())?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_root.as_ptr(), &mut vfs) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let total_bytes = (vfs.f_blocks as u64).saturating_mul(vfs.f_frsize as u64);
    if !found || total_bytes > 128 * MIB || vfs.f_files == 0 || vfs.f_files > 4096 {
        bail!("workspace needs a dedicated <=128MiB/4096-inode tmpfs");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn empty_group(group: &Path) -> Result<()> {
    let _ = write_cgroup_file(&group.join("cgroup.kill"), "1");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let events = fs::read_to_string(group.join("cgroup.events")).unwrap_or_default();
        if events.lines().any(|l| l.trim() == "populated 0") {
            break;
        }
        if std::time::Instant::now() >= deadline {
            bail!("job processes did not leave their cgroup");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fs::remove_dir(group)?;
    Ok(())
}

// ---------- Linux pre-exec confinement (RLIMIT, CLONE_NEWNET, UID drop, Landlock, Seccomp) ----------

#[cfg(target_os = "linux")]
#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

#[cfg(target_os = "linux")]
#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

#[cfg(target_os = "linux")]
fn network_filter_program() -> Result<Vec<SockFilter>> {
    let (arch, pair, denied): (u32, u32, Vec<u32>) = if cfg!(target_arch = "x86_64") {
        (
            0xc000_003e,
            53,
            vec![
                41, 42, 43, 49, 50, 101, 288, 425, 426, 427, 29, 30, 31, 64, 65, 66, 67, 68, 69,
                70, 71, 220, 248, 249, 250, 298, 321,
            ],
        )
    } else if cfg!(target_arch = "aarch64") {
        let mut d = vec![117, 198, 200, 201, 202, 203, 242, 425, 426, 427];
        d.extend(186..198);
        d.extend([217, 218, 219, 241, 280]);
        (0xc000_00b7, 199, d)
    } else {
        bail!("network syscall filter needs Linux arm64 or x86_64");
    };

    let allow = 0x7fff_0000u32;
    let kill = 0x8000_0000u32;
    let refused = 0x0005_0001u32; // SECCOMP_RET_ERRNO | EPERM
    let f = |code, jt, jf, k| SockFilter { code, jt, jf, k };

    let mut ins = vec![
        f(0x20, 0, 0, 4),          // load arch
        f(0x15, 1, 0, arch),
        f(0x06, 0, 0, kill),
        f(0x20, 0, 0, 0),          // load nr
        f(0x35, 0, 1, 0x4000_0000),
        f(0x06, 0, 0, kill),       // no x32 ABI
        f(0x15, 0, 7, pair),       // socketpair?
        f(0x20, 0, 0, 16),         // domain
        f(0x15, 0, 4, 1),          // AF_UNIX
        f(0x20, 0, 0, 24),
        f(0x54, 0, 0, 0xf),        // type & 0xf
        f(0x15, 0, 1, 1),          // SOCK_STREAM
        f(0x06, 0, 0, allow),
        f(0x06, 0, 0, refused),
    ];
    for nr in denied {
        ins.push(f(0x15, 0, 1, nr));
        ins.push(f(0x06, 0, 0, refused));
    }
    ins.push(f(0x06, 0, 0, allow));
    Ok(ins)
}

#[cfg(target_os = "linux")]
fn install_network_filter() -> Result<()> {
    let ins = network_filter_program()?;
    let prog = SockFprog {
        len: ins.len() as u16,
        filter: ins.as_ptr(),
    };
    let rc = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog, 0, 0) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn restrict_filesystem(uid: u32, gid: u32, workspace: &str) -> Result<()> {
    use std::ffi::CString;
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

    let version = unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, 0usize, 0usize, 1usize) };
    if version < 3 {
        bail!("Landlock ABI >= 3 required (got {})", version);
    }

    let execute: u64 = 1;
    let write: u64 = 2;
    let read: u64 = 4;
    let read_dir: u64 = 8;
    let handled: u64 = (1u64 << 15) - 1;

    let attrs = LandlockRulesetAttr {
        handled_access_fs: handled,
    };
    let ruleset = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attrs as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0usize,
        )
    };
    if ruleset < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let ruleset_fd = ruleset as libc::c_int;

    let allow = |path: &str, access: u64, optional: bool, is_ws: bool| -> Result<()> {
        let c_path = CString::new(path)?;
        let flags = libc::O_PATH
            | if is_ws {
                libc::O_NOFOLLOW | libc::O_DIRECTORY
            } else {
                0
            };
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if optional && err.raw_os_error() == Some(libc::ENOENT) {
                return Ok(());
            }
            return Err(err.into());
        }
        let res = (|| -> Result<()> {
            if is_ws {
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::fstat(fd, &mut st) } != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                let cwd = std::env::current_dir()?;
                let real_ws = fs::canonicalize(path)?;
                if st.st_uid != uid || st.st_gid != gid || real_ws != cwd {
                    bail!("filesystem workspace does not match job identity");
                }
            }
            let rule = LandlockPathBeneathAttr {
                allowed_access: access,
                parent_fd: fd,
            };
            let rc = unsafe {
                libc::syscall(
                    SYS_LANDLOCK_ADD_RULE,
                    ruleset_fd,
                    1usize, // LANDLOCK_RULE_PATH_BENEATH
                    &rule as *const LandlockPathBeneathAttr,
                    0usize,
                )
            };
            if rc != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        })();
        unsafe { libc::close(fd) };
        res
    };

    let res = (|| -> Result<()> {
        allow(workspace, handled, false, true)?;
        for path in ["/usr", "/bin", "/lib", "/lib64"] {
            allow(path, execute | read | read_dir, true, false)?;
        }
        for path in [
            "/etc/ld.so.cache",
            "/etc/localtime",
            "/proc/cpuinfo",
            "/proc/meminfo",
        ] {
            allow(path, read, true, false)?;
        }
        allow("/proc/self", read | read_dir, false, false)?;
        for path in ["/dev/null", "/dev/zero"] {
            allow(path, read | write, false, false)?;
        }
        for path in ["/dev/urandom", "/dev/random"] {
            allow(path, read, true, false)?;
        }
        let rc = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0usize) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    })();

    unsafe { libc::close(ruleset_fd) };
    res
}

pub fn verify_network_filter() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            bail!("network syscall filter probe fork failed");
        }
        if pid == 0 {
            let ok = (|| -> Result<()> {
                if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                    bail!("no_new_privs failed");
                }
                install_network_filter()?;
                for fam in [libc::AF_INET, libc::AF_INET6] {
                    let fd = unsafe { libc::socket(fam, libc::SOCK_STREAM, 0) };
                    if fd >= 0 {
                        unsafe { libc::close(fd) };
                        bail!("socket allowed");
                    }
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EPERM) {
                        bail!("unexpected errno");
                    }
                }
                Ok(())
            })();
            unsafe { libc::_exit(if ok.is_ok() { 0 } else { 1 }) };
        }
        let mut status: libc::c_int = 0;
        if unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
            bail!("network syscall filter probe wait failed");
        }
        if !(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0) {
            bail!("network syscall filter probe failed");
        }
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(())
    }
}

/// Apply RLIMITs and Linux privilege/namespace/Landlock/seccomp isolation.
/// Intended to run inside a fresh child process immediately before `execvp`.
#[cfg(unix)]
pub fn apply_process_sandbox(
    memory_mb: i64,
    time_limit: f64,
    network: bool,
    launch_id: Option<&JobIdentity>,
) -> Result<()> {
    let linux_root = is_linux_root();

    let set_lim = |resource: libc::c_int, value: libc::rlim_t| -> Result<()> {
        let rl = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        let rc = unsafe { libc::setrlimit(resource as _, &rl) };
        if rc != 0 && linux_root {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    };

    if memory_mb > 0 {
        let mem_bytes = (memory_mb as u64).saturating_mul(1024 * 1024) as libc::rlim_t;
        set_lim(libc::RLIMIT_AS as _, mem_bytes)?;
        set_lim(libc::RLIMIT_DATA as _, mem_bytes)?;
    }
    let cpu = (time_limit + 1.0).ceil().max(1.0) as libc::rlim_t;
    set_lim(libc::RLIMIT_CPU as _, cpu)?;
    set_lim(libc::RLIMIT_FSIZE as _, 64 * 1024 * 1024)?;
    set_lim(libc::RLIMIT_CORE as _, 0)?;
    set_lim(libc::RLIMIT_NOFILE as _, 64)?;

    #[cfg(target_os = "linux")]
    if linux_root {
        set_lim(libc::RLIMIT_NPROC as _, 64)?;

        if network {
            let strict_netns = matches!(
                std::env::var("GRADER_REQUIRE_NETNS")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "1" | "true" | "yes" | "on"
            );
            let ret = unsafe { libc::unshare(libc::CLONE_NEWNET) };
            if ret != 0 {
                let err = std::io::Error::last_os_error();
                eprintln!(
                    "[grader] WARNING: unshare(CLONE_NEWNET) failed ({}); continuing with rlimits",
                    err
                );
                if strict_netns {
                    eprintln!(
                        "[grader] FATAL: {} (GRADER_REQUIRE_NETNS=1); refusing to run",
                        SANDBOX_REFUSED_MARKER
                    );
                    unsafe { libc::_exit(SANDBOX_REFUSED_RC) };
                }
            }
        }

        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            bail!("cannot enable no_new_privs");
        }
        if unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) } != 1 {
            bail!("no_new_privs did not take effect");
        }

        let (uid, gid, ws) = match launch_id {
            Some(id) => (
                id.uid,
                id.gid,
                id.workspace.as_deref().unwrap_or(""),
            ),
            None => {
                let (u, g) = sandbox_identity(None)?;
                (u, g, "")
            }
        };

        unsafe {
            if libc::setgroups(0, std::ptr::null()) != 0
                || libc::setgid(gid) != 0
                || libc::setuid(uid) != 0
                || libc::geteuid() != uid
                || libc::getegid() != gid
            {
                bail!("sandbox identity did not take effect");
            }
        }

        if let Some(id) = launch_id {
            if ws.is_empty() {
                bail!("missing job filesystem boundary");
            }
            restrict_filesystem(id.uid, id.gid, ws)?;
            install_network_filter()?;
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (network, launch_id);
    }

    unsafe {
        let _ = libc::setsid();
    }
    Ok(())
}

#[allow(dead_code)]
fn _keep_command_used() -> Option<Command> {
    None
}

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use thiserror::Error;

pub const MAX_FILE: usize = 64 * 1024 * 1024;
pub const MAX_INDEX: usize = 16 * 1024 * 1024;

static HEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-f0-9]{64}$").expect("valid hex regex"));

#[derive(Debug, Error)]
#[error("{0}")]
pub struct FilesUnavailable(pub String);

pub fn file_backend() -> Result<String, FilesUnavailable> {
    let mode = std::env::var("GRADER_FILE_STORAGE").unwrap_or_else(|_| "supabase".into());
    if mode != "local" && mode != "supabase" {
        return Err(FilesUnavailable(
            "GRADER_FILE_STORAGE must be local or supabase".into(),
        ));
    }
    Ok(mode)
}

fn logical_key(bucket: &str, name: &str) -> Result<String, FilesUnavailable> {
    for val in [bucket, name] {
        if val.is_empty()
            || val.len() > 1024
            || val.chars().any(|c| (c as u32) < 32 || c == '\\')
        {
            return Err(FilesUnavailable("invalid asset path".into()));
        }
        if val.starts_with('/') || val.split('/').any(|p| p == "." || p == ".." || p.is_empty()) {
            return Err(FilesUnavailable("noncanonical asset path".into()));
        }
    }
    if bucket.contains('/') {
        return Err(FilesUnavailable("invalid asset bucket".into()));
    }
    Ok(format!("{}/{}", bucket, name))
}

fn is_public_name(name: &str) -> bool {
    name.ends_with(".pdf")
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn current_euid() -> u32 {
    0
}

pub fn root(public: bool) -> Result<PathBuf, FilesUnavailable> {
    let setting = if public {
        "GRADER_PUBLIC_FILE_ROOT"
    } else {
        "GRADER_PRIVATE_FILE_ROOT"
    };
    let value = std::env::var(setting).unwrap_or_default();
    let path = PathBuf::from(&value);
    if value.is_empty()
        || !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(FilesUnavailable(
            "asset root must be canonical and absolute".into(),
        ));
    }
    let canonical = fs::canonicalize(&path)
        .map_err(|_| FilesUnavailable("asset root missing or unreadable".into()))?;
    if canonical != path {
        return Err(FilesUnavailable(
            "asset root must be canonical and absolute".into(),
        ));
    }
    let workspace = PathBuf::from(
        std::env::var("GRADER_WORKSPACE_ROOT")
            .unwrap_or_else(|_| "/var/lib/newbiegrader/workspaces".into()),
    );
    if path == workspace || path.starts_with(&workspace) || workspace.starts_with(&path) {
        return Err(FilesUnavailable(
            "asset roots must be outside workspaces".into(),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let info = fs::symlink_metadata(&path)
            .map_err(|_| FilesUnavailable("asset root unreadable".into()))?;
        let mode = info.mode() & 0o7777;
        let allowed = if public {
            matches!(mode, 0o700 | 0o750 | 0o2750)
        } else {
            mode == 0o700
        };
        let euid = current_euid();
        if !info.is_dir() || (info.uid() != 0 && info.uid() != euid) || !allowed {
            return Err(FilesUnavailable(
                "asset root needs trusted ownership/private permissions".into(),
            ));
        }
        for anc in path.ancestors().skip(1) {
            let s = fs::symlink_metadata(anc)
                .map_err(|_| FilesUnavailable("unsafe asset ancestor".into()))?;
            let m = s.mode();
            if (s.uid() != 0 && s.uid() != euid)
                || ((m & 0o022) != 0 && (m & (libc::S_ISVTX as u32)) == 0)
            {
                return Err(FilesUnavailable("unsafe asset ancestor".into()));
            }
        }
    }
    Ok(path)
}

#[cfg(unix)]
fn read_secure(folder: &Path, name: &str, limit: usize) -> Result<Vec<u8>, FilesUnavailable> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::FromRawFd;

    let folder_meta = fs::metadata(folder)
        .map_err(|_| FilesUnavailable("asset folder unreadable".into()))?;
    let mask = if (folder_meta.mode() & 0o050) != 0 {
        0o027
    } else {
        0o077
    };
    let target = folder.join(name);
    let c_path = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| FilesUnavailable("invalid asset path".into()))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(FilesUnavailable("missing or unreadable backend asset".into()));
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file
        .metadata()
        .map_err(|_| FilesUnavailable("asset stat failed".into()))?;
    let euid = current_euid();
    if !meta.is_file()
        || (meta.uid() != 0 && meta.uid() != euid)
        || meta.nlink() != 1
        || (meta.mode() & mask) != 0
        || meta.len() as usize > limit
    {
        return Err(FilesUnavailable("unsafe or oversized asset".into()));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.by_ref()
        .take((limit + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|_| FilesUnavailable("failed reading asset".into()))?;
    if buf.len() > limit {
        return Err(FilesUnavailable("oversized asset".into()));
    }
    Ok(buf)
}

#[cfg(not(unix))]
fn read_secure(folder: &Path, name: &str, limit: usize) -> Result<Vec<u8>, FilesUnavailable> {
    let data = fs::read(folder.join(name))
        .map_err(|_| FilesUnavailable("missing backend asset".into()))?;
    if data.len() > limit {
        return Err(FilesUnavailable("oversized asset".into()));
    }
    Ok(data)
}

fn read_index(folder: &Path) -> Result<Value, FilesUnavailable> {
    let raw = read_secure(folder, "index.json", MAX_INDEX)?;
    let val: Value =
        serde_json::from_slice(&raw).map_err(|_| FilesUnavailable("invalid asset index".into()))?;
    if val.get("schema").and_then(|v| v.as_i64()) != Some(1) {
        return Err(FilesUnavailable("invalid asset index".into()));
    }
    let objs = val
        .get("objects")
        .and_then(|v| v.as_object())
        .ok_or_else(|| FilesUnavailable("invalid asset index".into()))?;
    for (key, item) in objs {
        let Some((bucket, name)) = key.split_once('/') else {
            return Err(FilesUnavailable("invalid indexed path".into()));
        };
        logical_key(bucket, name)?;
        let sha = item
            .get("sha256")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let size = item.get("size").and_then(|v| v.as_u64());
        if !HEX_RE.is_match(sha) || size.map(|s| s as usize > MAX_FILE).unwrap_or(true) {
            return Err(FilesUnavailable("invalid indexed object".into()));
        }
    }
    Ok(val)
}

pub fn download(bucket: &str, name: &str) -> Result<Vec<u8>, FilesUnavailable> {
    let key = logical_key(bucket, name)?;
    let pub_root = root(true)?;
    let pub_idx = read_index(&pub_root)?;
    let (folder, idx) = if pub_idx["objects"].get(&key).is_some() {
        (pub_root, pub_idx)
    } else {
        let priv_root = root(false)?;
        let priv_idx = read_index(&priv_root)?;
        (priv_root, priv_idx)
    };
    let item = idx["objects"]
        .get(&key)
        .ok_or_else(|| FilesUnavailable("required backend asset is missing".into()))?;
    let expected_sha = item["sha256"].as_str().unwrap_or("");
    let expected_size = item["size"].as_u64().unwrap_or(0) as usize;
    let data = read_secure(&folder, &format!("{}.blob", expected_sha), MAX_FILE)?;
    let actual_sha = hex::encode(Sha256::digest(&data));
    if data.len() != expected_size || actual_sha != expected_sha {
        return Err(FilesUnavailable("backend asset checksum mismatch".into()));
    }
    Ok(data)
}

pub fn download_public_pdf(bucket: &str, name: &str) -> Result<Option<Vec<u8>>, FilesUnavailable> {
    let key = logical_key(bucket, name)?;
    if !name.ends_with(".pdf") {
        return Err(FilesUnavailable("public PDF required".into()));
    }
    let folder = root(true)?;
    let idx = read_index(&folder)?;
    let Some(item) = idx["objects"].get(&key) else {
        return Ok(None);
    };
    let expected_sha = item["sha256"].as_str().unwrap_or("");
    let expected_size = item["size"].as_u64().unwrap_or(0) as usize;
    let data = read_secure(&folder, &format!("{}.blob", expected_sha), MAX_FILE)?;
    let actual_sha = hex::encode(Sha256::digest(&data));
    if data.len() != expected_size || actual_sha != expected_sha {
        return Err(FilesUnavailable("backend PDF checksum mismatch".into()));
    }
    Ok(Some(data))
}

pub fn validate_files(role: &str, verify_bytes: bool) -> Result<Value, FilesUnavailable> {
    if file_backend()? != "local" {
        return Ok(serde_json::json!({"storage": "supabase"}));
    }
    let pub_root = root(true)?;
    let priv_root = PathBuf::from(std::env::var("GRADER_PRIVATE_FILE_ROOT").unwrap_or_default());
    if !priv_root.is_absolute()
        || fs::canonicalize(&priv_root).ok().as_ref() != Some(&priv_root)
        || pub_root == priv_root
        || priv_root.starts_with(&pub_root)
        || pub_root.starts_with(&priv_root)
    {
        return Err(FilesUnavailable(
            "public/private asset roots must be separate/canonical".into(),
        ));
    }
    if role != "api" {
        let priv_verified = root(false)?;
        let pub_keys: HashSet<String> = read_index(&pub_root)?["objects"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let priv_keys: HashSet<String> = read_index(&priv_verified)?["objects"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        if !pub_keys.is_disjoint(&priv_keys) {
            return Err(FilesUnavailable("duplicate public/private asset paths".into()));
        }
    }
    let mut total = 0usize;
    let categories: &[bool] = if role == "api" { &[true] } else { &[true, false] };
    for &public in categories {
        let folder = root(public)?;
        let idx = read_index(&folder)?;
        let objs = idx["objects"].as_object().unwrap();
        if verify_bytes {
            for key in objs.keys() {
                let (bucket, name) = key.split_once('/').unwrap();
                if (public && !(name.ends_with(".pdf") || name.ends_with(".in") || name.ends_with(".out")))
                    || (!public && is_public_name(name))
                {
                    return Err(FilesUnavailable("asset in wrong access category".into()));
                }
                download(bucket, name)?;
            }
        }
        total += objs.len();
    }
    Ok(serde_json::json!({
        "storage": "local",
        "objects": total,
        "checksums_verified": verify_bytes,
    }))
}

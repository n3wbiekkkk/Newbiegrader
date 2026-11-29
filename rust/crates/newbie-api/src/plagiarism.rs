use blake2::digest::{consts::U8, Digest};
use blake2::Blake2b;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

type Blake2b64 = Blake2b<U8>;

pub const K_DEFAULT: usize = 12;
pub const W_DEFAULT: usize = 6;
pub const MIN_NORMALIZED_LEN: usize = 50;
pub const MAX_ROWS: usize = 2000;

const PY_KEYWORDS: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif",
    "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda",
    "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield", "None",
    "True", "False", "self", "abs", "all", "any", "append", "bin", "bool", "bytes", "callable",
    "chr", "clear", "copy", "count", "dict", "divmod", "enumerate", "eval", "exec", "extend",
    "filter", "float", "format", "frozenset", "get", "getattr", "hasattr", "hash", "hex", "index",
    "input", "insert", "int", "isinstance", "issubclass", "iter", "items", "join", "keys", "len",
    "list", "lower", "lstrip", "map", "max", "min", "next", "object", "open", "ord", "pop", "pow",
    "print", "range", "read", "readline", "remove", "replace", "repr", "reverse", "reversed",
    "round", "rstrip", "set", "setattr", "slice", "sorted", "split", "startswith", "str", "strip",
    "sum", "super", "tuple", "type", "upper", "values", "write", "zip", "sys", "math",
    "collections", "heapq", "bisect", "itertools", "functools", "operator", "stdin", "stdout",
    "stderr", "argv", "deque", "defaultdict", "inf", "gcd", "sqrt", "comb", "permutations",
    "Counter",
];

const C_KEYWORDS: &[&str] = &[
    "auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else",
    "enum", "extern", "float", "for", "goto", "if", "inline", "int", "long", "register",
    "restrict", "return", "short", "signed", "sizeof", "static", "struct", "switch", "typedef",
    "union", "unsigned", "void", "volatile", "while", "bool", "true", "false", "nullptr",
    "class", "public", "private", "protected", "template", "namespace", "using", "new", "delete",
    "this", "operator", "virtual", "constexpr", "try", "catch", "throw", "friend", "explicit",
    "mutable", "typename", "cin", "cout", "cerr", "endl", "printf", "scanf", "getline", "puts",
    "malloc", "calloc", "realloc", "free", "memset", "memcpy", "sort", "swap", "min", "max",
    "push_back", "pop_back", "push", "pop", "size", "empty", "begin", "end", "clear", "resize",
    "insert", "erase", "front", "back", "first", "second", "make_pair", "find", "count",
    "accumulate", "substr", "length", "abs", "sqrt", "pow", "log", "floor", "ceil", "gcd",
    "vector", "map", "set", "pair", "string", "queue", "stack", "priority_queue", "deque",
    "array", "list", "unordered_map", "unordered_set", "bitset", "iostream", "algorithm", "cstdio",
    "cstring", "cmath", "climits", "cstdlib", "utility", "numeric", "cctype", "sstream", "fstream",
    "std", "main", "size_t", "ios", "sync_with_stdio", "tie", "fopen", "fclose", "fprintf",
];

fn is_c_family(language: &str) -> bool {
    let lang = language.trim().to_ascii_lowercase();
    if lang.is_empty() {
        return false;
    }
    matches!(
        lang.as_str(),
        "c" | "cpp" | "c++" | "cc" | "cxx" | "h" | "hpp" | "c/cpp" | "cxx/clang"
    ) || lang.contains("c++")
        || lang.contains("++")
        || lang.starts_with("cpp")
        || lang.starts_with("clang")
        || lang.starts_with("gcc")
        || lang.starts_with("g++")
}

fn is_escaped(bytes: &[u8], idx: usize) -> bool {
    let mut bs = 0usize;
    let mut j = idx;
    while j > 0 && bytes[j - 1] == b'\\' {
        bs += 1;
        j -= 1;
    }
    bs % 2 == 1
}

fn strip_comments(code: &str, language: &str) -> String {
    let c_fam = is_c_family(language);
    let bytes = code.as_bytes();
    let n = bytes.len();
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    while i < n {
        let ch = bytes[i];
        if ch == b'"' || ch == b'\'' {
            let triple = i + 2 < n && bytes[i + 1] == ch && bytes[i + 2] == ch;
            let qlen = if triple { 3 } else { 1 };
            let mut j = i + qlen;
            let mut found = None;
            while j + qlen <= n {
                if bytes[j..j + qlen].iter().all(|&b| b == ch)
                    && (qlen > 1 || !is_escaped(bytes, j))
                {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(pos) = found {
                out.extend_from_slice(&bytes[i..pos + qlen]);
                i = pos + qlen;
            } else {
                out.extend_from_slice(&bytes[i..]);
                break;
            }
            continue;
        }
        if c_fam && i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            let mut nl = i + 2;
            while nl < n && bytes[nl] != b'\n' {
                nl += 1;
            }
            if nl >= n {
                break;
            }
            out.push(b' ');
            i = nl + 1;
            continue;
        }
        if c_fam && i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let mut end = i + 2;
            while end + 1 < n && !(bytes[end] == b'*' && bytes[end + 1] == b'/') {
                end += 1;
            }
            out.push(b' ');
            i = if end + 1 < n { end + 2 } else { n };
            continue;
        }
        if !c_fam && ch == b'#' {
            let mut nl = i + 1;
            while nl < n && bytes[nl] != b'\n' {
                nl += 1;
            }
            if nl >= n {
                break;
            }
            out.push(b' ');
            i = nl + 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn normalize(code: &str, language: &str) -> String {
    let stripped = strip_comments(code, language);
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tokenize(norm: &str) -> Vec<String> {
    let chars: Vec<char> = norm.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == ' ' {
            i += 1;
            continue;
        }
        if ch.is_alphanumeric() || ch == '_' {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            toks.push(chars[i..j].iter().collect());
            i = j;
        } else {
            toks.push(ch.to_string());
            i += 1;
        }
    }
    toks
}

fn abstract_tokens(tokens: &[String], language: &str) -> Vec<String> {
    let kws: HashSet<&str> = if is_c_family(language) {
        C_KEYWORDS.iter().copied().collect()
    } else {
        PY_KEYWORDS.iter().copied().collect()
    };
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let head = tok.chars().next().unwrap_or('\0');
        if (head.is_alphabetic() || head == '_') && !kws.contains(tok.as_str()) {
            let next_id = seen.len();
            let idx = *seen.entry(tok.clone()).or_insert(next_id);
            out.push(format!("\x00{}", idx));
        } else {
            out.push(tok.clone());
        }
    }
    out
}

fn gram_hash(gram: &str) -> u64 {
    let mut hasher = Blake2b64::new();
    hasher.update(gram.as_bytes());
    let out = hasher.finalize();
    u64::from_be_bytes(out.into())
}

fn winnow(hashes: &[u64], w: usize) -> HashSet<u64> {
    let n = hashes.len();
    if n == 0 || w <= 1 || n <= w {
        return hashes.iter().copied().collect();
    }
    let mut picked = HashSet::new();
    let mut window: VecDeque<(usize, u64)> = VecDeque::new();
    for (idx, &h) in hashes.iter().enumerate() {
        while let Some(&(_, back_h)) = window.back() {
            if back_h > h {
                window.pop_back();
            } else {
                break;
            }
        }
        window.push_back((idx, h));
        let left = idx + 1 - w;
        while let Some(&(front_idx, _)) = window.front() {
            if front_idx < left {
                window.pop_front();
            } else {
                break;
            }
        }
        if let Some(&(_, min_h)) = window.front() {
            picked.insert(min_h);
        }
    }
    picked
}

pub fn fingerprints(code: &str, k: usize, w: usize, language: &str) -> HashSet<u64> {
    let norm = normalize(code, language);
    fingerprints_from_normalized(&norm, k, w, language)
}

fn fingerprints_from_normalized(norm: &str, k: usize, w: usize, language: &str) -> HashSet<u64> {
    let k = k.max(1);
    let w = w.max(1);
    let toks = abstract_tokens(&tokenize(norm), language);
    if toks.len() < k {
        return HashSet::new();
    }
    let hashes: Vec<u64> = toks
        .windows(k)
        .map(|win| gram_hash(&win.join("\x1f")))
        .collect();
    winnow(&hashes, w)
}

pub fn similar_pairs(
    rows: &[Value],
    threshold: f64,
    k: usize,
    w: usize,
    same_language_only: bool,
) -> anyhow::Result<Vec<Value>> {
    if rows.len() > MAX_ROWS {
        anyhow::bail!("too many rows ({} > {})", rows.len(), MAX_ROWS);
    }
    struct Prepped {
        id: String,
        name: String,
        lang: String,
        key: String,
        len: usize,
        fps: HashSet<u64>,
    }

    let mut prepped = Vec::new();
    for row in rows {
        let lang = row
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let code = row.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let norm = normalize(code, &lang);
        if norm.len() < MIN_NORMALIZED_LEN {
            continue;
        }
        let id = row
            .get("id")
            .and_then(|v| v.as_str().map(String::from).or_else(|| v.as_i64().map(|n| n.to_string())))
            .unwrap_or_default();
        let name = row
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let fps = fingerprints_from_normalized(&norm, k, w, &lang);
        prepped.push(Prepped {
            id,
            name,
            key: lang.trim().to_ascii_lowercase(),
            lang,
            len: norm.len(),
            fps,
        });
    }

    let mut out = Vec::new();
    for i in 0..prepped.len() {
        for j in (i + 1)..prepped.len() {
            let a = &prepped[i];
            let b = &prepped[j];
            if same_language_only && a.key != b.key {
                continue;
            }
            if a.fps.is_empty() || b.fps.is_empty() {
                continue;
            }
            let inter = a.fps.intersection(&b.fps).count();
            let union = a.fps.len() + b.fps.len() - inter;
            let sim = if union > 0 {
                inter as f64 / union as f64
            } else {
                0.0
            };
            if sim >= threshold {
                let lang_label = if a.key == b.key {
                    a.lang.clone()
                } else {
                    format!("{}/{}", a.lang, b.lang)
                };
                out.push(json!({
                    "a_id": a.id,
                    "a_name": a.name,
                    "b_id": b.id,
                    "b_name": b.name,
                    "language": lang_label,
                    "similarity": (sim * 10000.0).round() / 10000.0,
                    "normalized_len_a": a.len,
                    "normalized_len_b": b.len,
                    "matches": inter,
                }));
            }
        }
    }

    out.sort_by(|x, y| {
        let sx = x["similarity"].as_f64().unwrap_or(0.0);
        let sy = y["similarity"].as_f64().unwrap_or(0.0);
        sy.partial_cmp(&sx)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| x["a_id"].as_str().cmp(&y["a_id"].as_str()))
            .then_with(|| x["b_id"].as_str().cmp(&y["b_id"].as_str()))
    });
    Ok(out)
}

use anyhow::Result;
use clap::{Parser, Subcommand};
use newbie_core::{HostSettings, Language, Problem};
use newbie_grader::checkers::show_diff;
use newbie_grader::loader::{list_problems, load_problem};
use newbie_grader::runner::{
    job_entrypoint, judge_test, prepare_command, supervise_entrypoint, GraderError, SandboxMode,
};
use newbie_grader::sandbox::{
    apply_process_sandbox, load_launch_identity_from_env, verify_network_filter,
    PRIVILEGE_REFUSED_MARKER, PRIVILEGE_REFUSED_RC,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "newbie-grader", about = "Newbiegrader Rust judging engine")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List local problems
    List,
    /// Show problem statement
    Info { problem: String },
    /// Judge a solution file against a problem
    Run {
        problem: String,
        solution: PathBuf,
        #[arg(long)]
        time_limit: Option<f64>,
        #[arg(long)]
        memory_limit: Option<i64>,
        #[arg(long)]
        strict: bool,
        #[arg(long)]
        stop_on_fail: bool,
        #[arg(long, short = 'v')]
        verbose: bool,
        #[arg(long)]
        no_color: bool,
        #[arg(long, default_value_t = 1)]
        jobs: usize,
        #[arg(long)]
        json: Option<PathBuf>,
    },
}

fn problems_dir() -> PathBuf {
    if let Ok(p) = std::env::var("GRADER_PROBLEMS_DIR") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("problems")
}

fn cmd_list() -> Result<i32> {
    let dir = problems_dir();
    let probs = list_problems(&dir)?;
    if probs.is_empty() {
        println!("No problems directory or no problems found.");
        return Ok(0);
    }
    println!(
        "{:<14}{:<32}{:<8}{:<8}{:<6}CHECKER",
        "ID", "TITLE", "TL", "MEM", "TESTS"
    );
    println!("{}", "-".repeat(80));
    for p in probs {
        println!(
            "{:<14}{:<32}{:<8}{}MB{:<4}{:<6}{}",
            p.pid,
            p.title.chars().take(30).collect::<String>(),
            p.time_limit,
            p.memory_limit,
            "",
            p.tests.len(),
            p.checker
        );
    }
    Ok(0)
}

fn cmd_info(pid: &str) -> Result<i32> {
    let p = load_problem(&problems_dir(), pid)?;
    println!("{} — {}", p.pid, p.title);
    println!(
        "TL={}s MEM={}MB checker={} tests={}",
        p.time_limit,
        p.memory_limit,
        p.checker,
        p.tests.len()
    );
    println!();
    println!("{}", p.description.chars().take(6000).collect::<String>());
    Ok(0)
}

fn cmd_run(
    pid: String,
    solution: PathBuf,
    time_limit: Option<f64>,
    memory_limit: Option<i64>,
    strict: bool,
    stop_on_fail: bool,
    verbose: bool,
    _no_color: bool,
    jobs_arg: usize,
    json_out: Option<PathBuf>,
) -> Result<i32> {
    let mut prob: Problem = load_problem(&problems_dir(), &pid)?;
    if let Some(tl) = time_limit {
        prob.time_limit = tl;
    }
    if let Some(ml) = memory_limit {
        prob.memory_limit = ml;
    }
    if !solution.exists() {
        anyhow::bail!("Solution file not found: {}", solution.display());
    }

    println!("Problem: {} — {}", prob.pid, prob.title);
    println!(
        "  tests={}  TL={}s  MEM={}MB  checker={}{}",
        prob.tests.len(),
        prob.time_limit,
        prob.memory_limit,
        prob.checker,
        if strict { "  STRICT" } else { "" }
    );
    let ext = solution
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s))
        .unwrap_or_default();
    let lang = Language::from_ext(&ext);
    println!("{}", "-".repeat(64));

    let tmp = tempfile::Builder::new().prefix("grader_").tempdir()?;
    let (cmd, disp, warnings) = match prepare_command(&solution, tmp.path(), None) {
        Ok(v) => v,
        Err(GraderError::Compile(e)) => {
            println!("[CE] Compile Error");
            println!("{}", e.0.chars().take(4000).collect::<String>());
            println!("Score: 0/100  → 0 passed");
            return Ok(1);
        }
        Err(e) => return Err(e.into()),
    };

    println!("build ok: {}", disp);
    if !warnings.is_empty() {
        println!("build warnings:");
        for ln in warnings.lines().take(15) {
            println!("  {}", ln.chars().take(200).collect::<String>());
        }
    }
    println!("run: {}", cmd.join(" "));
    let _ = HostSettings::default();
    let jobs = if stop_on_fail && jobs_arg > 1 {
        println!("(note: --stop-on-fail forces --jobs 1)");
        1
    } else {
        jobs_arg.max(1)
    };
    println!("{}", "-".repeat(64));

    let mut results = Vec::new();
    let mut stop = false;
    for (idx, tc) in prob.tests.iter().enumerate() {
        if stop {
            results.push((tc.name.clone(), "SKIP".to_string(), 0.0, 0.0, 0.0));
            continue;
        }
        let j = match judge_test(&cmd, tc, &prob, strict, verbose, lang, true, true, None) {
            Ok(v) => v,
            Err(e) => {
                println!("[ENV] {}", e);
                println!("No verdict recorded: fix the execution environment, not the solution.");
                return Ok(2);
            }
        };
        println!(
            "test {:02} ({}): [{}]  wall={:.3}s cpu={:.3}s peak={:.1}MB",
            idx + 1,
            tc.name,
            j.verdict,
            j.wall_s,
            j.cpu_s,
            j.peak_mb
        );
        if j.verdict == "WA" {
            println!("  → Wrong Answer. diff:");
            for line in show_diff(&tc.expected, &j.actual_stdout, 20).lines() {
                println!("  {}", line);
            }
        } else if j.verdict != "AC" && !j.detail.is_empty() {
            println!("  → {}: {}", j.verdict, j.detail.lines().next().unwrap_or(""));
        }
        let failed = j.verdict != "AC";
        results.push((tc.name.clone(), j.verdict, j.wall_s, j.cpu_s, j.peak_mb));
        if failed && stop_on_fail {
            println!("  (stopping on first failure: --stop-on-fail)");
            stop = true;
        }
    }
    let _ = jobs;

    let passed = results.iter().filter(|r| r.1 == "AC").count();
    let total = prob.tests.len();
    let score = if total > 0 { (100 * passed) / total } else { 0 };
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, v, _, _, _) in &results {
        *counts.entry(v.as_str()).or_insert(0) += 1;
    }
    println!("{}", "-".repeat(64));
    let summ: Vec<String> = counts.iter().map(|(k, v)| format!("{}:{}", k, v)).collect();
    if passed == total {
        println!(
            "ACCEPTED  {}/{}  score={}/100  [{}]",
            passed,
            total,
            score,
            summ.join("  ")
        );
    } else {
        println!(
            "REJECTED  {}/{}  score={}/100  [{}]",
            passed,
            total,
            score,
            summ.join("  ")
        );
    }

    if let Some(out_path) = json_out {
        let payload = json!({
            "problem": prob.pid,
            "title": prob.title,
            "solution": solution.to_string_lossy(),
            "command": cmd,
            "limits": {"time_s": prob.time_limit, "memory_mb": prob.memory_limit},
            "checker": if strict { "exact" } else { prob.checker.as_str() },
            "results": results.iter().map(|(name, v, w, c, m)| json!({
                "test": name,
                "verdict": v,
                "wall_s": (w * 10000.0).round() / 10000.0,
                "cpu_s": (c * 10000.0).round() / 10000.0,
                "peak_mb": (m * 100.0).round() / 100.0,
            })).collect::<Vec<_>>(),
            "passed": passed,
            "total": total,
            "score": score,
            "accepted": passed == total,
        });
        fs::write(&out_path, serde_json::to_string_pretty(&payload)?)?;
        println!("JSON report: {}", out_path.display());
    }

    Ok(if passed == total { 0 } else { 1 })
}

fn handle_internal_modes(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) == Some("--verify-network-filter") {
        return Some(match verify_network_filter() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{}", e);
                1
            }
        });
    }

    if args.get(1).map(String::as_str) == Some("--job") {
        return Some(match job_entrypoint(&problems_dir()) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("job failed: {}", e);
                1
            }
        });
    }

    if args.get(1).map(String::as_str) == Some("--supervise") {
        // Usage: --supervise <pid_file> <expected_parent> [--sandbox <mem> <tl> | --compile-sandbox <mem> <tl>] -- <cmd...>
        let Some(pid_file) = args.get(2) else {
            return Some(127);
        };
        let expected_parent: i32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
        let mut idx = 4;
        let mut mode = SandboxMode::None;
        if let Some(flag) = args.get(idx).map(String::as_str) {
            if flag == "--sandbox" || flag == "--compile-sandbox" {
                let mem: i64 = args.get(idx + 1).and_then(|s| s.parse().ok()).unwrap_or(256);
                let tl: f64 = args.get(idx + 2).and_then(|s| s.parse().ok()).unwrap_or(2.0);
                mode = if flag == "--sandbox" {
                    SandboxMode::Runtime {
                        memory_mb: mem,
                        time_limit: tl,
                    }
                } else {
                    SandboxMode::Compile {
                        memory_mb: mem,
                        time_limit: tl,
                    }
                };
                idx += 3;
            }
        }
        if args.get(idx).map(String::as_str) == Some("--") {
            idx += 1;
        }
        let cmd = &args[idx..];
        return Some(supervise_entrypoint(
            Path::new(pid_file),
            expected_parent,
            mode,
            cmd,
        ));
    }

    if matches!(
        args.get(1).map(String::as_str),
        Some("--sandbox") | Some("--compile-sandbox")
    ) {
        let network = args[1] == "--sandbox";
        let mem: i64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(256);
        let tl: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(2.0);
        let cmd_idx = if args.get(4).map(String::as_str) == Some("--") {
            5
        } else {
            4
        };
        if cmd_idx >= args.len() {
            eprintln!("[grader] FATAL: {}; missing command", PRIVILEGE_REFUSED_MARKER);
            return Some(PRIVILEGE_REFUSED_RC);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let launch_id = match load_launch_identity_from_env() {
                Ok(v) => v,
                Err(_) => {
                    eprintln!("[grader] FATAL: {}; refusing to run", PRIVILEGE_REFUSED_MARKER);
                    return Some(PRIVILEGE_REFUSED_RC);
                }
            };
            if apply_process_sandbox(mem, tl, network, launch_id.as_ref()).is_err() {
                eprintln!("[grader] FATAL: {}; refusing to run", PRIVILEGE_REFUSED_MARKER);
                return Some(PRIVILEGE_REFUSED_RC);
            }
            let err = std::process::Command::new(&args[cmd_idx])
                .args(&args[cmd_idx + 1..])
                .exec();
            eprintln!(
                "[grader] FATAL: {}; exec failed: {}",
                PRIVILEGE_REFUSED_MARKER, err
            );
            return Some(PRIVILEGE_REFUSED_RC);
        }
        #[cfg(not(unix))]
        {
            let _ = (network, mem, tl);
            return Some(1);
        }
    }

    None
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = handle_internal_modes(&args) {
        std::process::exit(code);
    }

    let cli = Cli::parse();
    let res = match cli.command {
        Commands::List => cmd_list(),
        Commands::Info { problem } => cmd_info(&problem),
        Commands::Run {
            problem,
            solution,
            time_limit,
            memory_limit,
            strict,
            stop_on_fail,
            verbose,
            no_color,
            jobs,
            json,
        } => cmd_run(
            problem,
            solution,
            time_limit,
            memory_limit,
            strict,
            stop_on_fail,
            verbose,
            no_color,
            jobs,
            json,
        ),
    };

    match res {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    }
}

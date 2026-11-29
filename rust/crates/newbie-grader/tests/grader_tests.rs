use newbie_core::{HostSettings, Problem, TestCase};
use newbie_grader::{run_playground, run_submission};

fn sample_problem() -> Problem {
    Problem {
        pid: "aplusb".into(),
        title: "A + B".into(),
        time_limit: 1.0,
        memory_limit: 64,
        checker: "token".into(),
        tolerance: 1e-6,
        description: "Add two integers.".into(),
        tests: vec![
            TestCase {
                name: "01".into(),
                input: "1 2\n".into(),
                expected: "3\n".into(),
            },
            TestCase {
                name: "1001".into(),
                input: "10 20\n".into(),
                expected: "30\n".into(),
            },
        ],
        difficulty: "easy".into(),
        level: 1,
        tags: vec!["Implementation".into()],
        samples: vec!["01".into()],
        hidden: false,
        no: 1,
        is_published: true,
    }
}

fn settings() -> HostSettings {
    HostSettings {
        memory_cap_mb: 256,
        judge_jobs: 1,
        cpu_quota: 2.0,
        ram_mb: 2048,
    }
}

#[test]
fn test_submission_python_ac_and_wa() {
    let prob = sample_problem();
    let res_ac = run_submission(
        &prob,
        ".py",
        "a, b = map(int, input().split())\nprint(a + b)\n",
        "samples",
        &settings(),
    );
    assert_eq!(res_ac["verdict"], "AC", "res: {}", res_ac);
    assert_eq!(res_ac["accepted"], true);
    assert_eq!(res_ac["passed"], 2);
    assert_eq!(res_ac["score"], 100);

    let res_wa = run_submission(
        &prob,
        ".py",
        "a, b = map(int, input().split())\nprint(a - b)\n",
        "practice-failures",
        &settings(),
    );
    assert_eq!(res_wa["verdict"], "REJECTED");
    assert_eq!(res_wa["accepted"], false);
    assert_eq!(res_wa["passed"], 0);
    assert_eq!(res_wa["results"][0]["verdict"], "WA");
    assert!(res_wa["results"][0]["diff"].as_str().is_some());
    assert!(res_wa["results"][1]["input"].as_str().is_some());
}

#[test]
fn test_submission_cpp_ac_and_ce() {
    let prob = sample_problem();
    let res_ac = run_submission(
        &prob,
        ".cpp",
        "#include <iostream>\nusing namespace std;\nint main(){ long long a,b; if(cin>>a>>b) cout<<a+b<<\"\\n\"; }\n",
        "samples",
        &settings(),
    );
    assert_eq!(res_ac["verdict"], "AC", "cpp ac res: {}", res_ac);

    let res_ce = run_submission(
        &prob,
        ".cpp",
        "int main() { broken_syntax }\n",
        "samples",
        &settings(),
    );
    assert_eq!(res_ce["verdict"], "CE");
    assert_eq!(res_ce["counts"]["CE"], 2);
    assert!(!res_ce["compile_error"].as_str().unwrap_or("").is_empty());
}

#[test]
fn test_submission_c_ac_and_re() {
    let prob = sample_problem();
    let res_ac = run_submission(
        &prob,
        ".c",
        "#include <stdio.h>\nint main(void){ int a,b; if(scanf(\"%d %d\",&a,&b)==2) printf(\"%d\\n\",a+b); return 0; }\n",
        "samples",
        &settings(),
    );
    assert_eq!(res_ac["verdict"], "AC", "c ac res: {}", res_ac);

    let res_re = run_submission(
        &prob,
        ".py",
        "import sys\nsys.exit(2)\n",
        "samples",
        &settings(),
    );
    assert_eq!(res_re["verdict"], "REJECTED");
    assert_eq!(res_re["results"][0]["verdict"], "RE");
}

#[test]
fn test_playground_tle_and_ok() {
    let ok = run_playground(
        None,
        ".py",
        "print(input().strip()[::-1])\n",
        "abc\n",
        1.0,
        64,
        &settings(),
    );
    assert_eq!(ok["verdict"], "OK");
    assert_eq!(ok["stdout"], "cba\n");

    let tle = run_playground(
        None,
        ".py",
        "while True:\n    pass\n",
        "",
        0.2,
        64,
        &settings(),
    );
    assert_eq!(tle["verdict"], "TLE");
}

#[test]
fn test_submission_ole() {
    let mut prob = sample_problem();
    prob.tests.truncate(1);
    let res = run_submission(
        &prob,
        ".py",
        "chunk = 'A' * 1048576\nfor _ in range(40):\n    print(chunk)\n",
        "samples",
        &settings(),
    );
    assert_eq!(res["results"][0]["verdict"], "OLE");
}

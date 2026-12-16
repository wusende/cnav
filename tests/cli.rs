use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "cnav-cli-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_cnav"))
}

/// 隔离环境：独立 HOME / XDG / 关闭项目索引，避免读取真实用户状态。
fn isolated(home: &Path, cwd: &Path) -> Command {
    let state = home.join("state");
    let config = home.join("config");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&config).unwrap();
    let mut c = bin();
    c.env_clear()
        .env("HOME", home)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_CONFIG_HOME", &config)
        .env("CNAV_PROJECTS", "off")
        .current_dir(cwd);
    c
}

fn run(mut cmd: Command) -> Output {
    cmd.output().unwrap()
}

fn stdout_str(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn help_version_and_init() {
    let tmp = TempDir::new("help");
    let out = run({
        let mut c = isolated(tmp.path(), tmp.path());
        c.arg("--help");
        c
    });
    assert!(out.status.success());
    let help = stdout_str(&out);
    assert!(help.contains("cnav init"));
    assert!(help.contains("CNAV_PROJECTS"));
    assert!(help.contains("--json"));

    let out = run({
        let mut c = isolated(tmp.path(), tmp.path());
        c.arg("--version");
        c
    });
    assert!(out.status.success());
    assert_eq!(
        stdout_str(&out).trim(),
        format!("cnav {}", env!("CARGO_PKG_VERSION"))
    );

    for (shell, needle) in [
        ("zsh", "compdef"),
        ("bash", "complete -F"),
        ("fish", "function c"),
    ] {
        let out = run({
            let mut c = isolated(tmp.path(), tmp.path());
            c.args(["init", shell]);
            c
        });
        assert!(out.status.success(), "init {shell} failed: {out:?}");
        let init = stdout_str(&out);
        assert!(init.contains(needle), "init {shell} missing {needle}");
        if shell == "bash" {
            assert!(!init.contains("mapfile"), "bash 3.2 兼容性回退: {init}");
        }
        if shell == "fish" {
            assert!(
                init.contains("--print0"),
                "fish wrapper must use --print0: {init}"
            );
        }
    }
    let out = run({
        let mut c = isolated(tmp.path(), tmp.path());
        c.args(["init", "powershell"]);
        c
    });
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn doctor_alias_and_optional_projects() {
    let tmp = TempDir::new("doctor");
    for arg in ["doctor", "--doctor"] {
        let out = run({
            let mut c = isolated(tmp.path(), tmp.path());
            c.arg(arg);
            c
        });
        assert!(out.status.success(), "doctor failed: {out:?}");
        let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
        assert_eq!(v["tool"], "cnav");
        assert_eq!(v["ok"], true);
        let checks = v["checks"].as_array().unwrap();
        let find = |name: &str| checks.iter().find(|c| c["name"] == name).unwrap().clone();
        assert_eq!(find("version")["status"], "ok");
        assert_eq!(find("history-writable")["status"], "ok");
        assert_eq!(find("projects-yaml")["status"], "skip");
        assert_eq!(find("projects-find")["status"], "skip");
    }

    // 显式配置了不存在的索引 → warn，不误报 ok
    let out = run({
        let mut c = isolated(tmp.path(), tmp.path());
        c.env("CNAV_PROJECTS", tmp.path().join("missing.yaml"));
        c.arg("doctor");
        c
    });
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    let checks = v["checks"].as_array().unwrap();
    let py = checks
        .iter()
        .find(|c| c["name"] == "projects-yaml")
        .unwrap();
    assert_eq!(py["status"], "warn");
}

#[test]
fn headless_search_history_and_json() {
    let tmp = TempDir::new("search");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("alpha")).unwrap();
    fs::create_dir_all(work.join("beta")).unwrap();

    let out = run({
        let mut c = isolated(home, &work);
        c.arg("al");
        c
    });
    assert!(out.status.success());
    assert_eq!(
        stdout_str(&out).trim(),
        work.join("alpha").to_string_lossy()
    );
    let hist = fs::read_to_string(home.join("state/cnav/history.json")).unwrap();
    assert!(hist.contains("alpha"), "history not recorded: {hist}");

    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--json", "alpha"]);
        c
    });
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    assert_eq!(v["total"], 1);
    assert_eq!(v["returned"], 1);
    assert_eq!(
        v["candidates"][0]["path"],
        work.join("alpha").to_string_lossy().as_ref()
    );

    let out = run({
        let mut c = isolated(home, &work);
        c.arg("no-such-dir-xyz");
        c
    });
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no matching directory"));

    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--json", "al"]);
        c
    });
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    assert_eq!(v["query"], "al");
    assert!(v["total"].as_u64().unwrap() >= 1);
    let first = &v["candidates"][0];
    assert_eq!(first["path"], work.join("alpha").to_string_lossy().as_ref());
}

#[test]
fn search_base_cwd_vs_home() {
    let tmp = TempDir::new("base");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(home.join("homedir")).unwrap();

    // 默认从 cwd 搜，不越级找到 home 下的 homedir
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("homedir");
        c
    });
    assert_eq!(out.status.code(), Some(1));

    // --base home 显式切回 HOME
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--base", "home", "homedir"]);
        c
    });
    assert!(out.status.success());
    assert_eq!(
        stdout_str(&out).trim(),
        home.join("homedir").to_string_lossy()
    );
}

#[test]
fn completion_sorted_dedup_and_history_works() {
    let tmp = TempDir::new("complete");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("doc_b")).unwrap();
    fs::create_dir_all(work.join("doc_a")).unwrap();
    fs::create_dir_all(home.join("history/doc_b")).unwrap();
    fs::create_dir_all(home.join("history/doc_c")).unwrap();

    let state_dir = home.join("state/cnav");
    fs::create_dir_all(&state_dir).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let hist = serde_json::json!({
        home.join("history/doc_b").to_string_lossy().to_string(): {"count": 5, "last": now},
        home.join("history/doc_c").to_string_lossy().to_string(): {"count": 2, "last": now},
    });
    fs::write(state_dir.join("history.json"), hist.to_string()).unwrap();

    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--complete", "doc"]);
        c
    });
    assert!(out.status.success());
    let lines: Vec<_> = stdout_str(&out).lines().map(str::to_string).collect();
    assert_eq!(lines, ["doc_a", "doc_b", "doc_c"]);
}

#[cfg(unix)]
#[test]
fn non_utf8_paths_and_control_names() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let tmp = TempDir::new("nonutf8");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    let name_bytes = b"bad\xffdir".to_vec();
    let dir_path = work.join(std::ffi::OsString::from_vec(name_bytes.clone()));
    fs::create_dir_all(&dir_path).unwrap();
    // 含换行的目录不能进入按行补全协议
    fs::create_dir_all(work.join("zz\nline")).unwrap();

    let expected = dir_path.as_os_str().as_bytes().to_vec();
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("bad");
        c
    });
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut want = expected.clone();
    want.push(b'\n');
    assert_eq!(out.stdout, want, "stdout 应保留非 UTF-8 原始字节");
    assert!(Path::new(OsStr::from_bytes(&expected)).is_dir());

    // 直接把非 UTF-8 路径作为唯一参数（不经过搜索）也必须原字节返回
    let out = run({
        let mut c = isolated(home, &work);
        c.arg(&dir_path);
        c
    });
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut want = expected.clone();
    want.push(b'\n');
    assert_eq!(out.stdout, want, "直接路径参数应保留非 UTF-8 字节");

    // JSON 保留 lossy 显示字段，同时提供可逆 hex 字段
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--json", "bad"]);
        c
    });
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    let cand = &v["candidates"][0];
    assert_eq!(hex_decode(cand["path_hex"].as_str().unwrap()), expected);
    assert_eq!(
        hex_decode(cand["rel_hex"].as_str().unwrap()),
        b"bad\xffdir".to_vec()
    );

    // 补全：非换行目录可以出现，换行目录被过滤
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--complete", "bad"]);
        c
    });
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        text.lines().count(),
        1,
        "should emit one raw line: {text:?}"
    );

    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--complete", "zz"]);
        c
    });
    assert!(out.status.success());
    assert!(out.stdout.is_empty(), "control-char name must be skipped");
}

#[test]
fn projects_index_is_optional_and_configurable() {
    let tmp = TempDir::new("projects");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    let proj_dir = home.join("projdir");
    fs::create_dir_all(&proj_dir).unwrap();
    let index = home.join("projects.yaml");
    fs::write(
        &index,
        format!(
            "myproj:\n  path: \"{}\"\n  what: \"测试项目\"\n  tags: [demo]\n",
            proj_dir.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_PROJECTS", &index);
        c.arg("myproj");
        c
    });
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout_str(&out).trim(), proj_dir.to_string_lossy());

    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_PROJECTS", &index);
        c.arg("--complete");
        c.arg("my");
        c
    });
    assert!(out.status.success());
    assert!(stdout_str(&out).lines().any(|l| l == "myproj"));
}

#[test]
fn projects_management_commands() {
    let tmp = TempDir::new("projects-cli");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    let index = home.join("config/cnav/projects.yaml");
    let managed = |args: &[&str]| -> Output {
        let mut c = isolated(home, &work);
        c.env_remove("CNAV_PROJECTS");
        c.args(args);
        run(c)
    };

    // add：路径默认 cwd，自动落到 XDG 配置目录
    let out = managed(&[
        "projects", "add", "myproj", "--what", "说明", "--tags", "a,b",
    ]);
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let yaml = fs::read_to_string(&index).unwrap();
    assert!(yaml.contains("myproj"));
    assert!(yaml.contains("~/work"), "应存成 ~ 相对路径: {yaml}");
    assert!(yaml.contains("说明"));

    // list --json
    let out = managed(&["projects", "list", "--json"]);
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    assert_eq!(v["available"], true);
    assert_eq!(v["projects"][0]["name"], "myproj");
    assert_eq!(v["projects"][0]["exists"], true);
    assert_eq!(v["projects"][0]["path"], work.to_string_lossy().as_ref());

    // 补全能看到项目索引
    let out = managed(&["--complete", "my"]);
    assert!(stdout_str(&out).lines().any(|l| l == "myproj"));

    // add 更新：保留 tags，改 what；从另一个目录更新也必须保留原 path
    let other = home.join("other");
    fs::create_dir_all(&other).unwrap();
    let out = run({
        let mut c = isolated(home, &other);
        c.env_remove("CNAV_PROJECTS");
        c.args(["projects", "add", "myproj", "--what=更新"]);
        c
    });
    assert!(out.status.success());
    let yaml = fs::read_to_string(&index).unwrap();
    assert!(yaml.contains("更新"));
    assert!(
        yaml.contains("~/work"),
        "更新时不应把 path 改成 cwd: {yaml}"
    );
    assert!(
        !yaml.contains("~/other"),
        "更新时不应把 path 改成 cwd: {yaml}"
    );
    assert!(yaml.contains("tags"));
    assert!(
        yaml.contains("- a") || yaml.contains("[a"),
        "tags lost: {yaml}"
    );

    // path
    let out = managed(&["projects", "path"]);
    assert_eq!(stdout_str(&out).trim(), index.to_string_lossy());

    // remove 以及从 list 消失
    let out = managed(&["projects", "remove", "myproj"]);
    assert!(out.status.success());
    let out = managed(&["projects", "list", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    assert_eq!(v["projects"].as_array().unwrap().len(), 0);

    // 不存在的项目 remove 报错；不存在的目录 add 报错
    let out = managed(&["projects", "remove", "nope"]);
    assert_eq!(out.status.code(), Some(1));
    let out = managed(&["projects", "add", "bad", "/definitely/not/here"]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn search_base_env_and_depth_skip_config() {
    let tmp = TempDir::new("config");
    let home = tmp.path();
    let work = home.join("work");
    let deep = work.join("a/deepdir");
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir_all(work.join("sub/skipme")).unwrap();
    fs::create_dir_all(home.join("homedir")).unwrap();

    // CNAV_SEARCH_BASE=home
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_SEARCH_BASE", "home");
        c.arg("homedir");
        c
    });
    assert!(out.status.success());

    // 默认深度 4 能找到 work/a/deepdir
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("deepdir");
        c
    });
    assert!(out.status.success());
    assert_eq!(stdout_str(&out).trim(), deep.to_string_lossy());

    // CNAV_DEPTH=1 不扫第 2 层
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_DEPTH", "1");
        c.arg("deepdir");
        c
    });
    assert_eq!(out.status.code(), Some(1));

    // CNAV_SKIP_NAMES 追加剪枝目录
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("skipme");
        c
    });
    assert!(out.status.success());
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_SKIP_NAMES", "skipme");
        c.arg("skipme");
        c
    });
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn completion_supports_nested_paths_and_spaces() {
    let tmp = TempDir::new("complete-nested");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("apps/foo")).unwrap();
    fs::create_dir_all(work.join("dir with space")).unwrap();

    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--complete", "apps/f"]);
        c
    });
    assert!(out.status.success());
    assert_eq!(stdout_str(&out), "apps/foo\n");

    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--complete", "dir w"]);
        c
    });
    assert!(out.status.success());
    assert_eq!(stdout_str(&out), "dir with space\n");
}

#[test]
fn print0_preserves_newline_paths() {
    let tmp = TempDir::new("print0");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("line\nbreak")).unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--print0", "line\nbreak"]);
        c
    });
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut want = work
        .join("line\nbreak")
        .to_string_lossy()
        .into_owned()
        .into_bytes();
    want.push(0);
    assert_eq!(out.stdout, want);
}

#[test]
fn config_file_supplies_search_base() {
    let tmp = TempDir::new("config-file");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(home.join("homedir")).unwrap();
    let cfg = home.join("config/cnav/config.toml");
    fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    fs::write(&cfg, "search_base = \"home\"\n").unwrap();

    // isolated() sets CNAV_PROJECTS only; CNAV_SEARCH_BASE is absent, so config applies.
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("homedir");
        c
    });
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout_str(&out).trim(),
        home.join("homedir").to_string_lossy()
    );
}

#[test]
fn projects_concurrent_adds_are_serialized() {
    let tmp = TempDir::new("projects-concurrent");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    let index = home.join("config/cnav/projects.yaml");

    let mut c1 = isolated(home, &work);
    c1.env_remove("CNAV_PROJECTS");
    c1.args(["projects", "add", "proj-a"]);
    let mut c2 = isolated(home, &work);
    c2.env_remove("CNAV_PROJECTS");
    c2.args(["projects", "add", "proj-b"]);
    let mut p1 = c1.spawn().unwrap();
    let mut p2 = c2.spawn().unwrap();
    assert!(p1.wait().unwrap().success());
    assert!(p2.wait().unwrap().success());

    let out = run({
        let mut c = isolated(home, &work);
        c.env_remove("CNAV_PROJECTS");
        c.args(["projects", "list", "--json"]);
        c
    });
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    let names: Vec<_> = v["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"proj-a"));
    assert!(names.contains(&"proj-b"));
    assert!(fs::read_to_string(&index).unwrap().contains("proj-a"));
}

#[test]
fn shell_wrappers_handle_nul_output() {
    let bin = Path::new(env!("CARGO_BIN_EXE_cnav"));
    let bin_dir = bin.parent().unwrap();
    let tmp = TempDir::new("shell");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("line\nbreak")).unwrap();
    fs::create_dir_all(work.join("apps/foo")).unwrap();
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())
    );

    if Command::new("zsh")
        .arg("-c")
        .arg("exit 0")
        .status()
        .is_ok_and(|s| s.success())
    {
        let script = r#"eval "$(cnav init zsh)"
c "$TARGET"
pwd
"#;
        let out = Command::new("zsh")
            .env_clear()
            .env("HOME", home)
            .env("PATH", &path_env)
            .env("TARGET", "line\nbreak")
            .current_dir(&work)
            .arg("-c")
            .arg(script)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "zsh stderr={:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout_str(&out).ends_with(&format!("{}\n", work.join("line\nbreak").display())),
            "zsh cwd mismatch: {:?}",
            stdout_str(&out)
        );
    }

    if Command::new("bash")
        .arg("-c")
        .arg("exit 0")
        .status()
        .is_ok_and(|s| s.success())
    {
        let script = r#"eval "$(cnav init bash)"
c "$TARGET"
pwd
"#;
        let out = Command::new("bash")
            .env_clear()
            .env("HOME", home)
            .env("PATH", &path_env)
            .env("TARGET", "line\nbreak")
            .current_dir(&work)
            .arg("-c")
            .arg(script)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "bash stderr={:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout_str(&out).ends_with(&format!("{}\n", work.join("line\nbreak").display())),
            "bash cwd mismatch: {:?}",
            stdout_str(&out)
        );

        // Bash completion path: nested prefix returns the full replacement word
        let script = r#"eval "$(cnav init bash)"
COMP_WORDS=(c apps/f)
COMP_CWORD=1
_cnav_complete
printf '%s\n' "${COMPREPLY[@]}"
"#;
        let out = Command::new("bash")
            .env_clear()
            .env("HOME", home)
            .env("PATH", &path_env)
            .current_dir(&work)
            .arg("-c")
            .arg(script)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(stdout_str(&out), "apps/foo\n");
    }
}

fn hex_decode(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[cfg(unix)]
fn close_stdout_pipe(cmd: &mut Command) {
    use std::os::unix::io::FromRawFd;
    let mut fds = [0i32; 2];
    // SAFETY: fds points to a valid two-element array.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: closing the read end makes all child writes fail with EPIPE.
    unsafe { libc::close(fds[0]) };
    // SAFETY: fds[1] is an owned pipe write fd we hand to the child.
    let wfile = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    cmd.stdout(std::process::Stdio::from(wfile));
}

#[test]
fn direct_paths_are_normalized_and_history_deduped() {
    let tmp = TempDir::new("normalize");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("foo")).unwrap();
    let expected_home = home.to_string_lossy().into_owned();
    let expected_work = work.to_string_lossy().into_owned();
    let expected_foo = work.join("foo").to_string_lossy().into_owned();
    let cases = [
        (".", expected_work.as_str()),
        ("..", expected_home.as_str()),
        ("./foo", expected_foo.as_str()),
        ("foo/", expected_foo.as_str()),
        ("../work/foo", expected_foo.as_str()),
    ];
    for (q, want) in cases {
        let out = run({
            let mut c = isolated(home, &work);
            c.arg(q);
            c
        });
        assert!(out.status.success(), "query {q} failed: {out:?}");
        assert_eq!(stdout_str(&out).trim(), want, "query {q}");
    }
    let hist = fs::read_to_string(home.join("state/cnav/history.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&hist).unwrap();
    let entries = v["entries"].as_object().unwrap();
    assert_eq!(entries.len(), 3, "history keys: {entries:?}");
    assert_eq!(entries[&expected_foo]["count"], 3);
    assert_eq!(entries[&expected_work]["count"], 1);
    assert_eq!(entries[&expected_home]["count"], 1);
}

#[test]
fn project_yaml_weird_keys_and_flow_entries_do_not_corrupt() {
    let tmp = TempDir::new("yaml-keys");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    let pdir = home.join("pdir");
    fs::create_dir_all(&pdir).unwrap();
    let managed = |args: &[&str]| -> Output {
        let mut c = isolated(home, &work);
        c.env_remove("CNAV_PROJECTS");
        c.args(args);
        run(c)
    };
    let pdir_s = pdir.to_string_lossy().into_owned();
    for name in [
        "a:b",
        "has space",
        "中文",
        "colon: trailing",
        "single'quote",
        "hash#tag",
        "\"quoted\"",
        "~tilde",
    ] {
        let out = managed(&["projects", "add", name, &pdir_s]);
        assert!(out.status.success(), "add {name}: {out:?}");
    }
    let out = managed(&["projects", "add", "--", "-lead", &pdir_s]);
    assert!(out.status.success(), "add -lead: {out:?}");
    let out = managed(&["projects", "remove", "--", "-lead"]);
    assert!(out.status.success(), "remove -lead: {out:?}");
    let out = managed(&["projects", "add", "evil\x1bname", &pdir_s]);
    assert_eq!(out.status.code(), Some(1), "control char name rejected");
    let out = managed(&["projects", "list", "--json"]);
    assert!(
        out.status.success(),
        "list: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    let names: Vec<_> = v["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 8, "names={names:?}");
    assert!(names.contains(&"a:b"));
    assert!(names.contains(&"colon: trailing"));

    // Existing index with flow-style and quoted colon entries must remain valid
    let fp = home.join("flow.yaml");
    fs::write(
        &fp,
        format!(
            "# top comment\nflowy: {{path: {pdir_s}, what: flow}}\n'quoted:colon':\n  path: {pdir_s}\n  what: q\nnormal:\n  path: {pdir_s}\n  what: n\n"
        ),
    )
    .unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_PROJECTS", &fp);
        c.args(["projects", "add", "fresh", &pdir_s]);
        c
    });
    assert!(out.status.success(), "flow add: {out:?}");
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_PROJECTS", &fp);
        c.args(["projects", "list", "--json"]);
        c
    });
    assert!(out.status.success(), "flow list: {out:?}");
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    assert_eq!(v["projects"].as_array().unwrap().len(), 4);
}

#[test]
fn project_index_tolerates_single_bad_entry() {
    let tmp = TempDir::new("yaml-bad-entry");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    let pdir = home.join("pdir");
    fs::create_dir_all(&pdir).unwrap();
    let index = home.join("projects.yaml");
    fs::write(
        &index,
        format!(
            "goodnote:\n  path: \"{}\"\n  what: good\nbadnote: \"scalar\"\n",
            pdir.to_string_lossy()
        ),
    )
    .unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_PROJECTS", &index);
        c.arg("goodnote");
        c
    });
    assert!(out.status.success(), "search failed: {out:?}");
    assert_eq!(stdout_str(&out).trim(), pdir.to_string_lossy());
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_PROJECTS", &index);
        c.arg("doctor");
        c
    });
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    let checks = v["checks"].as_array().unwrap();
    let find = checks
        .iter()
        .find(|c| c["name"] == "projects-find")
        .unwrap();
    assert_eq!(find["status"], "ok");
}

#[cfg(unix)]
#[test]
fn broken_pipe_commands_do_not_panic() {
    let tmp = TempDir::new("pipe");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("foo")).unwrap();
    for args in [
        vec!["--version"],
        vec!["--help"],
        vec!["init", "zsh"],
        vec!["doctor"],
        vec!["projects", "list"],
        vec!["projects", "path"],
        vec!["projects", "--help"],
        vec!["--json", "foo"],
        vec!["--complete", "f"],
    ] {
        let mut c = isolated(home, &work);
        c.args(&args);
        close_stdout_pipe(&mut c);
        let out = c.output().unwrap();
        assert_ne!(out.status.code(), Some(101), "panic for {args:?}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("panicked"),
            "panic msg for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "status for {args:?}: {out:?}");
    }
}

#[cfg(unix)]
#[test]
fn completion_skips_hidden_deleted_and_handles_backslash_names() {
    let tmp = TempDir::new("complete-fixes");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    for i in 0..55 {
        fs::create_dir_all(work.join(format!(".hid{i:02}"))).unwrap();
    }
    for i in 1..=3 {
        fs::create_dir_all(work.join(format!("vis{i}"))).unwrap();
    }
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--complete", ""]);
        c
    });
    assert!(out.status.success());
    let lines: Vec<_> = stdout_str(&out).lines().map(str::to_string).collect();
    assert_eq!(lines, ["vis1", "vis2", "vis3"]);

    fs::create_dir_all(work.join("a\\b")).unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--complete", "a\\"]);
        c
    });
    assert_eq!(stdout_str(&out), "a\\b\n");

    fs::create_dir_all(home.join("doc_alive")).unwrap();
    let state_dir = home.join("state/cnav");
    fs::create_dir_all(&state_dir).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let hist = serde_json::json!({
        home.join("doc_gone").to_string_lossy().to_string(): {"count": 99, "last": now},
        home.join("doc_alive").to_string_lossy().to_string(): {"count": 1, "last": now},
    });
    fs::write(state_dir.join("history.json"), hist.to_string()).unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--complete", "doc"]);
        c
    });
    assert_eq!(stdout_str(&out), "doc_alive\n");
}

#[test]
fn doctor_detects_broken_history_target_and_extra_args() {
    let tmp = TempDir::new("doctor-history-dir");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    let bad_state = home.join("state/cnav/history.json");
    fs::create_dir_all(&bad_state).unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("doctor");
        c
    });
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    let checks = v["checks"].as_array().unwrap();
    let hw = checks
        .iter()
        .find(|c| c["name"] == "history-writable")
        .unwrap();
    assert_eq!(hw["status"], "fail");
    assert_eq!(v["ok"], false);

    let out = run({
        let mut c = isolated(home, &work);
        c.args(["doctor", "extra"]);
        c
    });
    assert_eq!(out.status.code(), Some(2));
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["projects", "path", "extra"]);
        c
    });
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn home_unset_does_not_write_state_into_cwd() {
    let tmp = TempDir::new("no-home");
    let home = tmp.path();
    let work = home.join("work");
    let tmproot = home.join("tmproot");
    fs::create_dir_all(work.join("sub")).unwrap();
    fs::create_dir_all(&tmproot).unwrap();
    let mut c = bin();
    c.env_clear()
        .env("TMPDIR", &tmproot)
        .env("PATH", "/usr/bin:/bin")
        .env("CNAV_PROJECTS", "off")
        .current_dir(&work)
        .arg("sub");
    let out = run(c);
    assert!(out.status.success(), "out={out:?}");
    assert_eq!(stdout_str(&out).trim(), work.join("sub").to_string_lossy());
    assert!(!work.join(".local").exists(), "state leaked into cwd");
    assert!(!work.join(".config").exists());
    assert!(!work.join(".agents").exists());
    let entries: Vec<_> = fs::read_dir(&work)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1, "cwd polluted: {entries:?}");
    assert_eq!(entries[0], std::ffi::OsString::from("sub"));
}

#[test]
fn config_bom_and_invalid_env_fall_back_to_config() {
    let tmp = TempDir::new("config-fix");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(home.join("homedir")).unwrap();
    fs::create_dir_all(work.join("a/deepdir")).unwrap();
    fs::create_dir_all(work.join("sub/skip_me")).unwrap();
    let cfg_dir = home.join("config/cnav");
    fs::create_dir_all(&cfg_dir).unwrap();
    let cfg = cfg_dir.join("config.toml");

    fs::write(&cfg, "\u{feff}search_base = \"home\"\n").unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("homedir");
        c
    });
    assert!(out.status.success(), "BOM config ignored: {out:?}");

    fs::write(&cfg, "search_base = \"home\"\n").unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_SEARCH_BASE", "bogus");
        c.arg("homedir");
        c
    });
    assert!(
        out.status.success(),
        "invalid env should fall back: {out:?}"
    );

    fs::write(&cfg, "search_base = \"cwd\"\ndepth = 1\n").unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_DEPTH", "abc");
        c.arg("deepdir");
        c
    });
    assert_eq!(
        out.status.code(),
        Some(1),
        "depth=1 config should still apply"
    );

    fs::write(
        &cfg,
        "search_base = \"cwd\"\ndepth = 2\nskip_names = \"skip_me\"\n",
    )
    .unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_DEPTH", "abc");
        c.arg("deepdir");
        c
    });
    assert!(
        out.status.success(),
        "invalid depth env should fall back to d2"
    );
    let out = run({
        let mut c = isolated(home, &work);
        c.env("CNAV_SKIP_NAMES", " , ");
        c.arg("skip_me");
        c
    });
    assert_eq!(
        out.status.code(),
        Some(1),
        "empty env skip_names must fall back"
    );
}

#[cfg(unix)]
#[test]
fn dangling_history_symlink_keeps_link() {
    let tmp = TempDir::new("dangling-history");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("foo")).unwrap();
    let state_dir = home.join("state/cnav");
    fs::create_dir_all(&state_dir).unwrap();
    let target = home.join("real_history.json");
    std::os::unix::fs::symlink(&target, state_dir.join("history.json")).unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("foo");
        c
    });
    assert!(out.status.success());
    assert!(
        fs::symlink_metadata(state_dir.join("history.json"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let text = fs::read_to_string(&target).unwrap();
    assert!(text.contains("foo"), "target not written: {text}");
}

#[cfg(unix)]
#[test]
fn symlinked_directories_are_searchable_without_following_loops() {
    let tmp = TempDir::new("symlink-search");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("real/child")).unwrap();
    std::os::unix::fs::symlink("real", work.join("linkdir")).unwrap();
    std::os::unix::fs::symlink("..", work.join("loopdir")).unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--json", "linkdir"]);
        c
    });
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    assert_eq!(v["total"], 1);
    assert_eq!(v["candidates"][0]["rel"], "linkdir");
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--json", "child"]);
        c
    });
    let v: serde_json::Value = serde_json::from_str(&stdout_str(&out)).unwrap();
    assert_eq!(v["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(v["candidates"][0]["rel"], "real/child");
    let out = run({
        let mut c = isolated(home, &work);
        c.arg("loopdir");
        c
    });
    assert!(out.status.success(), "loop symlink direct jump: {out:?}");
}

#[cfg(unix)]
#[test]
fn deleted_cwd_warns_in_headless_mode() {
    let tmp = TempDir::new("deleted-cwd");
    let home = tmp.path();
    let gone = home.join("gone");
    fs::create_dir_all(&gone).unwrap();
    fs::create_dir_all(home.join("hhead")).unwrap();
    let bin = env!("CARGO_BIN_EXE_cnav");
    let script = r#"cd "$1" && rmdir "$1" && exec "$2" hhead"#;
    let out = Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg("sh")
        .arg(&gone)
        .arg(bin)
        .env_clear()
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("CNAV_PROJECTS", "off")
        .env("PATH", "/usr/bin:/bin")
        .current_dir(home)
        .output()
        .unwrap();
    assert!(out.status.success(), "out={out:?}");
    assert_eq!(
        stdout_str(&out).trim(),
        home.join("hhead").to_string_lossy()
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("original directory no longer exists"),
        "missing warning: {err:?}"
    );
}

#[test]
fn zsh_wrapper_keeps_percent_literal() {
    if !Command::new("zsh")
        .arg("-c")
        .arg("exit 0")
        .status()
        .is_ok_and(|s| s.success())
    {
        return;
    }
    let bin = Path::new(env!("CARGO_BIN_EXE_cnav"));
    let bin_dir = bin.parent().unwrap();
    let tmp = TempDir::new("zsh-percent");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("%F{red}EVIL")).unwrap();
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())
    );
    let script = r#"eval "$(cnav init zsh)"
c '%F{red}EVIL'
pwd
"#;
    let out = Command::new("zsh")
        .env_clear()
        .env("HOME", home)
        .env("PATH", &path_env)
        .env("CNAV_PROJECTS", "off")
        .current_dir(&work)
        .arg("-c")
        .arg(script)
        .output()
        .unwrap();
    assert!(out.status.success(), "zsh stderr={out:?}");
    let text = stdout_str(&out);
    assert_eq!(
        text.matches("%F{red}EVIL").count(),
        2,
        "percent mangled: {text:?}"
    );
    assert!(
        !text.contains("\u{1b}[31mEVIL"),
        "percent interpreted: {text:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn tui_pty_starts_and_exits() {
    use std::io::Write as _;
    use std::process::Stdio;
    if Command::new("script").arg("--version").output().is_err() {
        return; // util-linux script unavailable: skip
    }
    let tmp = TempDir::new("pty");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("aa")).unwrap();
    let bin = env!("CARGO_BIN_EXE_cnav");
    let mut child = Command::new("script")
        .arg("-qec")
        .arg(bin)
        .arg("/dev/null")
        .env_clear()
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
        )
        .env("CNAV_PROJECTS", "off")
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"\x1b").unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "pty stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&work.to_string_lossy().to_string()),
        "pty output missing cwd: {text:?}"
    );
}

#[test]
fn double_dash_allows_dash_named_dirs() {
    let tmp = TempDir::new("dash");
    let home = tmp.path();
    let work = home.join("work");
    fs::create_dir_all(work.join("--doctor")).unwrap();
    let out = run({
        let mut c = isolated(home, &work);
        c.args(["--", "--doctor"]);
        c
    });
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout_str(&out).trim(),
        work.join("--doctor").to_string_lossy()
    );
}

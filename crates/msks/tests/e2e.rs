//! End to end: the `msks` binary against a real `msksd` (with `fake-ch`),
//! over the unix socket and over TLS with the daemon's own CA.
//! Needs `qemu-img`; run after `cargo build --workspace`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin(name: &str) -> PathBuf {
    let msks = PathBuf::from(env!("CARGO_BIN_EXE_msks"));
    msks.with_file_name(name)
}

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
    port: u16,
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start() -> Daemon {
    start_env(&[])
}

fn start_env(extra: &[(&str, String)]) -> Daemon {
    start_in(tempfile::tempdir().unwrap(), extra)
}

/// A daemon on an existing state directory (a restart keeps the rows).
fn start_in(dir: tempfile::TempDir, extra: &[(&str, String)]) -> Daemon {
    // A free port, probed then released; tests run in parallel in one process.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let d = dir.path();
    let mut cmd = Command::new(bin("msksd"));
    // The suite mostly wants the original's open default; the closed one has its own test.
    cmd.env("MSKSD_EGRESS_DEFAULT", "open");
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let child = cmd
        .arg("serve")
        .env("MSKSD_STATE_DIR", d)
        .env("MSKSD_SOCKET", d.join("s.sock"))
        .env("MSKSD_HOST", "127.0.0.1")
        .env("MSKSD_PORT", port.to_string())
        .env("MSKSD_BOOTSTRAP_TOKEN", "boot-token")
        .env("MSKSD_CLOUD_HYPERVISOR", bin("fake-ch"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("msksd binary (run cargo build --workspace first)");
    let t = Instant::now();
    while !d.join("s.sock").exists() || !d.join("msks-ca.pem").exists() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "daemon did not come up"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(200));
    Daemon { child, dir, port }
}

/// A public key file for the client: a create without one refuses.
/// Written once per process: tests run in parallel, and rewriting the file
/// on every call (truncate, then write) let a reader see it empty.
fn test_pubkey() -> std::path::PathBuf {
    static P: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let p = std::env::temp_dir().join(format!("msks-e2e-{}.pub", std::process::id()));
        std::fs::write(
            &p,
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl e2e\n",
        )
        .unwrap();
        p
    })
    .clone()
}

/// The client with `--json`, so tests read the daemon's answers as data.
fn msks(
    url: &str,
    token: Option<&str>,
    ca: Option<&Path>,
    args: &[&str],
) -> (bool, String, String) {
    let mut a = vec!["--json"];
    a.extend_from_slice(args);
    msks_text(url, token, ca, &a)
}

/// The client as a person runs it: tables, no `--json` unless the args have it.
fn msks_text(
    url: &str,
    token: Option<&str>,
    ca: Option<&Path>,
    args: &[&str],
) -> (bool, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_msks"));
    c.args(args)
        .env("MSKSC_URL", url)
        .env("MSKSC_PUBKEY_FILE", test_pubkey())
        .env_remove("MSKSC_TOKEN")
        .env_remove("MSKSC_CAFILE");
    if let Some(t) = token {
        c.env("MSKSC_TOKEN", t);
    }
    if let Some(p) = ca {
        c.env("MSKSC_CAFILE", p);
    }
    let o = c.output().unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn unix_socket_lifecycle() {
    let d = start();
    let dir = d.dir.path();
    let base = dir.join("base.img");
    assert!(
        Command::new("qemu-img")
            .args(["create", "-f", "qcow2"])
            .arg(&base)
            .arg("64M")
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::write(dir.join("vmlinux"), b"k").unwrap();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);

    let (ok, out, _) = run(&["health"]);
    assert!(ok && out.contains("\"status\": \"ok\""), "{out}");

    // An events subscriber sees the whole lifecycle.
    let mut ev = Command::new(env!("CARGO_BIN_EXE_msks"))
        .args(["events", "--count", "14"])
        .env("MSKSC_URL", &url)
        .env_remove("MSKSC_TOKEN")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(700));

    let kernel = dir.join("vmlinux");
    let args = [
        "create",
        "w1",
        "--kernel",
        kernel.to_str().unwrap(),
        "--rootfs",
        base.to_str().unwrap(),
    ];
    let (ok, out, err) = run(&args);
    assert!(ok, "{err}");
    assert!(out.contains("\"status\": \"created\""), "{out}");
    let (ok, _, err) = run(&args);
    assert!(
        !ok && err.contains("409") && err.contains("workspace exists"),
        "{err}"
    );
    let (ok, _, err) = run(&["create", "Bad Name"]);
    assert!(!ok && err.contains("422"), "{err}");

    let (_, out, _) = run(&["start", "w1"]);
    assert!(out.contains("running"), "{out}");
    let (_, out, _) = run(&["ls"]);
    assert!(out.contains("w1") && out.contains("running"), "{out}");
    {
        use std::io::Write;
        let mut con = Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(["console", "w1"])
            .env("MSKSC_URL", &url)
            .env_remove("MSKSC_TOKEN")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut i = con.stdin.take().unwrap();
        i.write_all(b"ping-console\n").unwrap();
        i.flush().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        i.write_all(b"\x1dq").unwrap();
        let o = con.wait_with_output().unwrap();
        assert!(
            String::from_utf8_lossy(&o.stdout).contains("ping-console"),
            "console echo: {:?}",
            o.stdout
        );
    }
    {
        let p = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let spec = format!("{p}:localhost:8080");
        let (ok, out, err) = run(&["proxy", "add", "w1", "-L", &spec, "--label", "web"]);
        assert!(
            ok && out.contains("\"label\": \"web\"") && out.contains("\"status\": \"failed\""),
            "{out}{err}"
        );
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", p)).is_ok(),
            "listener is bound"
        );
        let (ok, out2, _) = run(&["proxy", "add", "w1", "-L", &spec]);
        assert!(
            ok && out2.contains("\"id\": 1"),
            "same spec answers the standing row: {out2}"
        );
        let other = format!("{p}:localhost:9090");
        let (ok, _, err) = run(&["proxy", "add", "w1", "-L", &other]);
        assert!(
            !ok && err.contains("409") && err.contains("already exists"),
            "{err}"
        );
        let (ok, out, _) = run(&["proxy", "add", "w1", "-R", "9200:localhost:9200"]);
        assert!(
            ok && out.contains("\"status\": \"stopped\""),
            "no tap in the fake setup: {out}"
        );
        let (_, out, _) = run(&["proxy", "ls"]);
        assert!(
            out.contains("\"direction\": \"remote\"") && out.contains("\"direction\": \"forward\""),
            "{out}"
        );
        let (ok, _, err) = run(&["proxy", "add", "w1", "-R", "bad"]);
        assert!(!ok && err.contains("-R wants RPORT:HOST:TPORT"), "{err}");
        let (ok, out, _) = run(&["proxy", "rm", "w1", "1"]);
        assert!(ok && out.contains("\"removed\": true"), "{out}");
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", p)).is_err(),
            "listener closed on removal"
        );
    }
    let (ok, _, err) = run(&["forward", "nope", "22"]);
    assert!(!ok && err.contains("4404"), "{err}");
    let (ok, _, err) = run(&["forward", "w1", "22"]);
    assert!(!ok && err.contains("4501"), "{err}");
    let (_, out, _) = run(&["stop", "w1"]);
    assert!(out.contains("stopped"), "{out}");
    let (_, out, _) = run(&["reset", "w1"]);
    assert!(out.contains("created"), "{out}");
    let (ok, out, _) = run(&["rm", "w1"]);
    assert!(ok && out.contains("deleted"), "{out}");
    let (ok, _, err) = run(&["info", "w1"]);
    assert!(!ok && err.contains("404"), "{err}");

    let t0 = std::time::Instant::now();
    while ev.try_wait().unwrap().is_none() && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = ev.kill();
    let mut frames = String::new();
    std::io::Read::read_to_string(ev.stdout.as_mut().unwrap(), &mut frames).unwrap();
    let kinds: Vec<String> = frames
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            match v["event"].as_str().unwrap() {
                "workspace.status" => format!("status:{}", v["data"]["status"].as_str().unwrap()),
                e => e.to_string(),
            }
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "workspace.created",
            "status:starting",
            "status:running",
            "proxy.failed",
            "proxy.created",
            "proxy.created",
            "proxy.removed",
            "status:stopping",
            "proxy.closed",
            "status:stopped",
            "proxy.closed",
            "status:created",
            "proxy.closed",
            "workspace.removed"
        ],
        "{frames}"
    );
}

#[test]
fn tls_with_bearer_tokens() {
    let d = start();
    let ca = d.dir.path().join("msks-ca.pem");
    let url = format!("https://127.0.0.1:{}", d.port);

    // No token: rejected.
    let (ok, _, err) = msks(&url, None, Some(&ca), &["ls"]);
    assert!(!ok && err.contains("401"), "{err}");
    // Wrong token: rejected.
    let (ok, _, err) = msks(&url, Some("nope"), Some(&ca), &["ls"]);
    assert!(!ok && err.contains("401"), "{err}");
    // Bootstrap token works and can mint another that works too.
    let (ok, out, err) = msks(
        &url,
        Some("boot-token"),
        Some(&ca),
        &["tokens", "create", "ci"],
    );
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let tok = v["token"].as_str().unwrap().to_string();
    let (ok, _, err) = msks(&url, Some(&tok), Some(&ca), &["ls"]);
    assert!(ok, "{err}");
    // Revoke it: the token stops working.
    let id = v["id"].as_i64().unwrap().to_string();
    let (ok, _, err) = msks(
        &url,
        Some("boot-token"),
        Some(&ca),
        &["tokens", "revoke", &id],
    );
    assert!(ok, "{err}");
    let (ok, _, _) = msks(&url, Some(&tok), Some(&ca), &["ls"]);
    assert!(!ok);
    // A client without the CA cannot verify the server.
    let (ok, _, _) = msks(&url, Some("boot-token"), None, &["ls"]);
    assert!(!ok);
}

/// Builds a synthetic image archive with the system `tar`.
fn make_image(dir: &Path, name: &str, version: &str) -> PathBuf {
    let src = dir.join(format!("src-{name}-{version}"));
    std::fs::create_dir_all(src.join("layer/boot")).unwrap();
    std::fs::create_dir_all(src.join("layer/disk")).unwrap();
    std::fs::write(src.join("layer/boot/vmlinuz"), b"kernel").unwrap();
    std::fs::write(src.join("layer/boot/initrd.img"), b"initrd").unwrap();
    let rootfs = src.join("layer/disk/rootfs.ext4");
    assert!(
        Command::new("qemu-img")
            .args(["create", "-f", "raw"])
            .arg(&rootfs)
            .arg("8M")
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::write(
        src.join("layer/disk/image.json"),
        serde_json::json!({"schema": 2, "name": name, "version": version,
            "cmdline": "console=ttyS0 root=/dev/vda rw"})
        .to_string(),
    )
    .unwrap();
    let tar = |args: &[&str], cwd: &Path| {
        assert!(
            Command::new("tar")
                .args(args)
                .current_dir(cwd)
                .status()
                .unwrap()
                .success()
        )
    };
    std::fs::create_dir_all(src.join("outer/l0")).unwrap();
    tar(
        &["cf", "../outer/l0/layer.tar", "boot", "disk"],
        &src.join("layer"),
    );
    std::fs::write(
        src.join("outer/manifest.json"),
        br#"[{"Layers":["l0/layer.tar"]}]"#,
    )
    .unwrap();
    let out = dir.join(format!("{name}-{version}.tar"));
    tar(
        &["cf", out.to_str().unwrap(), "manifest.json", "l0"],
        &src.join("outer"),
    );
    out
}

#[test]
fn images_rename_and_errors() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);

    let img = make_image(dir, "alp", "1.0");
    let (ok, out, err) = run(&["image", "import", img.to_str().unwrap()]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let hash = v["hash"].as_str().unwrap().to_string();
    let (_, out, _) = run(&["image", "ls"]);
    assert!(out.contains("alp"), "{out}");

    // Unknown image: named 404. A bare name resolves.
    let (ok, _, err) = run(&["create", "w0", "--image", "nope"]);
    assert!(!ok && err.contains("no such image: nope"), "{err}");
    let (ok, _, err) = run(&["create", "w1", "--image", "alp"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run(&["create", "w2", "--image", "alp:1.0"]);
    assert!(ok, "{err}");

    // Default image: a create with no image uses it.
    let (ok, _, err) = run(&["image", "default", "alp:1.0"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run(&["create", "w3"]);
    assert!(ok, "{err}");

    // An image in use cannot be removed.
    let (ok, _, err) = run(&["image", "rm", &hash]);
    assert!(!ok && err.contains("409"), "{err}");

    // Rename: 422 on the pattern, 409 on a taken name, ok otherwise.
    let (ok, _, err) = run(&["rename", "w1", "Bad_Name"]);
    assert!(!ok && err.contains("422"), "{err}");
    let (ok, _, err) = run(&["rename", "w1", "w2"]);
    assert!(!ok && err.contains("409"), "{err}");
    let (ok, out, err) = run(&["rename", "w1", "renamed"]);
    assert!(ok && out.contains("renamed"), "{out}{err}");
    let (ok, _, err) = run(&["info", "w1"]);
    assert!(!ok && err.contains("404"), "{err}");
    let (ok, _, _) = run(&["info", "renamed"]);
    assert!(ok);

    // Seed: a key, a login user and a payload bake a cidata disk at create.
    std::fs::write(dir.join("ud.yaml"), "#cloud-config\nruncmd: [true]\n").unwrap();
    let (ok, out, err) = run(&[
        "create",
        "seeded",
        "--image",
        "alp",
        "--ssh-key",
        PUBKEY,
        "--user",
        "alice",
        "--user-data-file",
        dir.join("ud.yaml").to_str().unwrap(),
    ]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let seed = dir
        .join("vms")
        .join(v["id"].as_str().unwrap())
        .join("seed.img");
    let bytes = std::fs::read(&seed).expect("seed.img baked at create");
    assert!(bytes.windows(6).any(|w| w == b"CIDATA") || bytes.windows(6).any(|w| w == b"cidata"));
    assert!(bytes.windows(8).any(|w| w == b"user-dat"));

    // The client refuses a keyless create, so make one through the API itself.
    let o = Command::new("curl")
        .args(["-s", "--unix-socket"])
        .arg(dir.join("s.sock"))
        .args(["-X", "POST", "-H", "content-type: application/json"])
        .args([
            "-d",
            r#"{"name":"nokey"}"#,
            "http://localhost/api/v1/workspaces",
        ])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("nokey"),
        "{o:?}"
    );

    // Clone: a copy under a new name, the allowlist stays unless asked.
    let (ok, out, err) = run(&["clone", "renamed", "cl1"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["name"], "cl1");
    assert_eq!(v["image_hash"].as_str().unwrap(), hash);
    let id = v["id"].as_str().unwrap();
    assert!(dir.join("volumes").join(format!("{id}.ext4")).exists());
    assert!(dir.join("vms").join(id).join("root.qcow2").exists());
    let (ok, _, err) = run(&["clone", "renamed", "cl1"]);
    assert!(!ok && err.contains("409"), "{err}");
    let (ok, out, err) = run(&["start", "cl1"]);
    assert!(out.contains("running"), "{ok} {out} {err}");
    let (ok, _, err) = run(&["clone", "cl1", "cl2"]);
    assert!(!ok && err.contains("stop it before cloning"), "{err}");

    // Resize: nothing named is a 400; the root only grows; home moves.
    let (ok, _, err) = run(&["resize", "cl1", "--cpus", "2"]);
    assert!(!ok && err.contains("409"), "running: {err}"); // cl1 is running
    let (_, _, _) = run(&["stop", "cl1"]);
    let (ok, _, err) = run(&["resize", "cl1"]);
    assert!(!ok && err.contains("nothing to resize"), "{err}");
    let (ok, _, err) = run(&["resize", "cl1", "--root-mib", "512"]);
    assert!(!ok && err.contains("only grows"), "{err}");
    let (ok, out, err) = run(&[
        "resize",
        "cl1",
        "--root-mib",
        "21000",
        "--home-mib",
        "2048",
        "--cpus",
        "2",
    ]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["root_mib"], 21000);
    assert_eq!(v["home_mib"], 2048);
    assert_eq!(v["cpus"], 2);
    assert_eq!(v["sizes_pending"], true);
    let changes = v["changes"].to_string();
    assert!(
        changes.contains("root grew") && changes.contains("home shrank"),
        "{changes}"
    );

    // Home export/import over the unix socket (curl is the raw client).
    let sock = dir.join("s.sock");
    let curl = |args: &[&str]| {
        let sink = !args.contains(&"-o");
        let o = Command::new("curl")
            .args(["-s", "-w", "%{http_code}", "--unix-socket"])
            .arg(&sock)
            .args(if sink {
                &["-o", "/dev/null"][..]
            } else {
                &[][..]
            })
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let exp = dir.join("home-export.img");
    let (ok, _, err) = run(&["home", "export", "cl1", "-o", exp.to_str().unwrap()]);
    assert!(ok, "{err}");
    assert_eq!(std::fs::metadata(&exp).unwrap().len(), 2048 * 1024 * 1024);
    assert!(!dir.join("home-export.img.part").exists());
    let junk = dir.join("junk");
    std::fs::write(&junk, vec![7u8; 3 * 1024 * 1024]).unwrap();
    let code = curl(&[
        "-X",
        "PUT",
        "-T",
        junk.to_str().unwrap(),
        "http://x/api/v1/workspaces/cl1/home",
    ]);
    assert_eq!(code, "400", "a non-ext4 body is refused");
    let (ok, _, err) = run(&["home", "import", "cl1", junk.to_str().unwrap()]);
    assert!(!ok && err.contains("400"), "{err}");
    let (ok, out, err) = run(&["home", "import", "cl1", exp.to_str().unwrap()]);
    assert!(ok, "the exported volume imports back: {err}");
    assert!(out.contains("{"), "{out}");
    let _ = std::fs::remove_file(&exp);

    // Storage report answers.
    let (ok, out, err) = run(&["storage"]);
    assert!(ok, "{err}");
    assert!(out.contains("{"), "{out}");
}

#[test]
fn put_patch_answer_405() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let base = dir.join("b.img");
    Command::new("qemu-img")
        .args(["create", "-f", "qcow2"])
        .arg(&base)
        .arg("8M")
        .output()
        .unwrap();
    std::fs::write(dir.join("vmlinux"), b"k").unwrap();
    let (ok, _, err) = msks(
        &url,
        None,
        None,
        &[
            "create",
            "w1",
            "--kernel",
            dir.join("vmlinux").to_str().unwrap(),
            "--rootfs",
            base.to_str().unwrap(),
        ],
    );
    assert!(ok, "{err}");
    let (st, body) = http_unix(&dir.join("s.sock"), "PATCH", "/api/v1/workspaces/w1");
    assert_eq!(st, 405, "{body}");
    assert!(body.contains("cannot be modified after create"), "{body}");
    let (st, _) = http_unix(&dir.join("s.sock"), "PUT", "/api/v1/workspaces/zzz");
    assert_eq!(st, 404);
    // `?owner=` is for operators; the daemon's own uid is one, and an
    // unknown user answers 404.
    let (st, body) = http_unix(
        &dir.join("s.sock"),
        "GET",
        "/api/v1/workspaces?owner=nobodyhere",
    );
    assert_eq!(st, 404, "{body}");
}

/// Minimal HTTP/1.1 over a unix socket (no body).
fn http_unix(sock: &Path, method: &str, path: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(sock).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    let status = buf.split(' ').nth(1).unwrap().parse().unwrap();
    (
        status,
        buf.split("\r\n\r\n").nth(1).unwrap_or("").to_string(),
    )
}

#[test]
fn host_mounts_lifecycle() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("shares");
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::create_dir_all(root.join("more")).unwrap();
    std::fs::create_dir_all(tmp.path().join("outside")).unwrap();
    // A virtiofsd that reports a good version and then idles.
    let fake = tmp.path().join("virtiofsd");
    std::fs::write(
        &fake,
        "#!/bin/sh\n[ \"$1\" = --version ] && { echo 'virtiofsd 1.13.0'; exit 0; }\nsleep 60\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let d = start_env(&[
        (
            "MSKSD_MOUNT_HOST_ROOTS",
            format!("[\"{}\"]", root.display()),
        ),
        ("MSKSD_VIRTIOFSD", fake.display().to_string()),
    ]);
    let dir = d.dir.path();
    let base = dir.join("base.img");
    Command::new("qemu-img")
        .args(["create", "-f", "qcow2"])
        .arg(&base)
        .arg("64M")
        .output()
        .unwrap();
    std::fs::write(dir.join("vmlinux"), b"k").unwrap();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);
    let kernel = dir.join("vmlinux");
    let data = root.join("data");
    let share = format!("{}:/mnt/data:ro", data.display());
    let (ok, out, err) = run(&[
        "create",
        "w1",
        "--kernel",
        kernel.to_str().unwrap(),
        "--rootfs",
        base.to_str().unwrap(),
        "--share",
        &share,
    ]);
    assert!(ok, "{err}");
    let row: serde_json::Value = serde_json::from_str(&out).unwrap();
    let id = row["id"].as_str().unwrap().to_string();
    assert_eq!(row["mounts"][0]["guest"], "/mnt/data");
    assert_eq!(row["mounts"][0]["mode"], "ro");
    assert_eq!(row["mount_issues"], serde_json::json!([]));

    // Refusals: outside the roots, shadowing, forbidden guest root.
    let outside = format!("{}:/mnt/x", tmp.path().join("outside").display());
    let (ok, _, err) = run(&["mount", "w1", &outside]);
    assert!(
        !ok && err.contains("outside the allowed host-share roots"),
        "{err}"
    );
    let nested = format!("{}:/mnt/data/sub", root.join("more").display());
    let (ok, _, err) = run(&["mount", "w1", &nested]);
    assert!(!ok && err.contains("shadows"), "{err}");
    let home = format!("{}:/home/msks", root.join("more").display());
    let (ok, _, err) = run(&["mount", "w1", &home]);
    assert!(!ok && err.contains("/home/msks"), "{err}");

    let more = format!("{}:/mnt/more", root.join("more").display());
    let (ok, out, err) = run(&["mount", "w1", &more]);
    assert!(ok && out.contains("(next start)"), "{out}{err}");
    let (ok, out, _) = run(&["umount", "w1", root.join("more").to_str().unwrap()]);
    assert!(
        ok && out.contains("/mnt/data") && !out.contains("/mnt/more"),
        "{out}"
    );
    let (ok, _, err) = run(&["umount", "w1", root.join("more").to_str().unwrap()]);
    assert!(!ok && err.contains("mounts no"), "{err}");

    // Start: one virtiofsd, its socket, the seed marker.
    let (ok, out, err) = run(&["start", "w1"]);
    assert!(ok && out.contains("running"), "{out}{err}");
    let vm = dir.join("vms").join(&id);
    let socks: Vec<_> = std::fs::read_dir(&vm)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("fs-hs-"))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(socks.iter().any(|n| n.ends_with(".sock")), "{socks:?}");
    assert!(vm.join("seed-mounts.sha").is_file());
    let (_, out, _) = run(&["info", "w1"]);
    let row: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(row["mounts_pending"], false, "{out}");
    let (_, _, _) = run(&["stop", "w1"]);
    let left = std::fs::read_dir(&vm).unwrap().flatten().any(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        n.starts_with("fs-hs-") && !n.ends_with(".log")
    });
    assert!(!left, "share sockets or pidfiles remain after stop");

    // A root that vanishes reads as a skipped mount; the start goes on.
    std::fs::remove_dir_all(&data).unwrap();
    let (_, out, _) = run(&["info", "w1"]);
    let row: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(row["mount_issues"][0]["kind"], "skipped", "{out}");
    let (ok, out, err) = run(&["start", "w1"]);
    assert!(ok && out.contains("running"), "{out}{err}");
    let (ok, _, _) = run(&["stop", "w1"]);
    assert!(ok);
}

#[test]
fn egress_posture_surface() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let base = dir.join("b.img");
    Command::new("qemu-img")
        .args(["create", "-f", "qcow2"])
        .arg(&base)
        .arg("8M")
        .output()
        .unwrap();
    std::fs::write(dir.join("vmlinux"), b"k").unwrap();
    let run = |a: &[&str]| msks(&url, None, None, a);
    let (ok, _, err) = run(&[
        "create",
        "w1",
        "--kernel",
        dir.join("vmlinux").to_str().unwrap(),
        "--rootfs",
        base.to_str().unwrap(),
    ]);
    assert!(ok, "{err}");

    let (ok, out, _) = run(&["egress", "show", "w1"]);
    assert!(ok && out.contains("\"mode\": \"allow\""), "{out}");
    // Static with nothing allowed is refused unless confirmed.
    let (ok, _, err) = run(&["egress", "mode", "w1", "static"]);
    assert!(!ok && err.contains("nothing effectively allowed"), "{err}");
    let (ok, _, err) = run(&["egress", "mode", "w1", "bogus"]);
    assert!(!ok && err.contains("egress_mode must be one of"), "{err}");
    let (ok, _, err) = run(&["egress", "mode", "w1", "static", "--allow", "bad host"]);
    assert!(!ok, "{err}");
    let (ok, out, err) = run(&[
        "egress",
        "mode",
        "w1",
        "static",
        "--allow",
        "example.com:443",
    ]);
    assert!(ok, "{err}");
    assert!(
        out.contains("\"mode\": \"static\"") && out.contains("example.com:443"),
        "{out}"
    );
    assert!(out.contains("\"applied\": false"), "{out}");
    // The list survives a mode change that omits it.
    let (ok, out, _) = run(&["egress", "mode", "w1", "interactive"]);
    assert!(ok && out.contains("example.com:443"), "{out}");
    let (ok, out, _) = run(&["egress", "ls", "w1"]);
    assert!(ok && out.trim() == "[]", "{out}");
    let (ok, _, err) = run(&["egress", "ls", "w1", "--decision", "nope"]);
    assert!(!ok && err.contains("decision must be one of"), "{err}");
    let (ok, _, err) = run(&["egress", "decide", "w1", "nosuchid", "allow"]);
    assert!(!ok && err.contains("no consent request"), "{err}");
    let (ok, _, err) = run(&["egress", "decide", "w1", "nosuchid", "maybe"]);
    assert!(
        !ok && err.contains("decision must be allow or deny"),
        "{err}"
    );
    let (ok, _, err) = run(&["egress", "revoke", "w1", "nosuchid"]);
    assert!(!ok && err.contains("no consent request"), "{err}");
    // A decider for an unknown workspace is turned away.
    let (ok, _, err) = run(&["egress", "watch", "nope", "--auto", "deny"]);
    assert!(!ok && err.contains("unknown workspace"), "{err}");
    // Switching back and clearing the list.
    let (ok, out, _) = run(&["egress", "mode", "w1", "allow", "--clear-allow"]);
    assert!(ok && out.contains("\"allow_list\": []"), "{out}");
    // A name two owners hold (the API creates for the caller only, so the
    // other owner's row goes straight into the daemon's database): the
    // decider is told the ambiguity, not "unknown workspace".
    msks_store::Store::open(&dir.join("msks.db"))
        .unwrap()
        .create_workspace(&msks_store::NewWorkspace {
            id: "bbbbbbbbbb".into(),
            owner_uid: 4242,
            name: Some("w1".into()),
            kernel: "k".into(),
            rootfs: "r".into(),
            egress_mode: "allow".into(),
            secret_coverage: "all".into(),
            ..Default::default()
        })
        .unwrap();
    let (ok, _, err) = run(&["egress", "watch", "w1", "--auto", "deny"]);
    assert!(!ok && err.contains("more than one owner"), "{err}");
}

#[test]
fn secrets_mint_unlock_revoke() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let base = dir.join("b.img");
    Command::new("qemu-img")
        .args(["create", "-f", "qcow2"])
        .arg(&base)
        .arg("8M")
        .output()
        .unwrap();
    std::fs::write(dir.join("vmlinux"), b"k").unwrap();
    let key = dir.join("id_ed25519");
    let o = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(o.status.success());
    let run = |a: &[&str]| msks_text(&url, None, None, a);
    let (ok, _, err) = run(&[
        "create",
        "w1",
        "--kernel",
        dir.join("vmlinux").to_str().unwrap(),
        "--rootfs",
        base.to_str().unwrap(),
        "--ssh-key",
        dir.join("id_ed25519.pub").to_str().unwrap(),
    ]);
    assert!(ok, "{err}");
    std::fs::write(dir.join("tok"), "ghp_realvalue\n").unwrap();
    let tok = dir.join("tok");
    let mint = |extra: &[&str]| {
        let mut a = vec![
            "secret",
            "mint",
            "--name",
            "GH",
            "--dest",
            "api.github.com",
            "--secret-file",
            tok.to_str().unwrap(),
        ];
        a.extend_from_slice(extra);
        run(&a)
    };
    // validation
    let (ok, _, err) = run(&[
        "secret",
        "mint",
        "--name",
        "1bad",
        "--dest",
        "a.com",
        "--secret-file",
        tok.to_str().unwrap(),
    ]);
    assert!(!ok && err.contains("name must be letters"), "{err}");
    let (ok, _, err) = run(&[
        "secret",
        "mint",
        "--name",
        "X",
        "--dest",
        "Bad Host",
        "--secret-file",
        tok.to_str().unwrap(),
    ]);
    assert!(!ok && err.contains("must be an exact hostname"), "{err}");
    let (ok, out, err) = mint(&["--workspace", "w1"]);
    assert!(ok && out.contains("sentinel: mskssec1_"), "{out}{err}");
    let (ok, _, err) = mint(&["--workspace", "w1"]);
    assert!(!ok && err.contains("already has a placeholder"), "{err}");
    let (ok, out, err) = run(&[
        "secret",
        "set",
        "github",
        "-t",
        "ghp_x",
        "--workspace",
        "w1",
    ]);
    assert!(
        ok && out.contains("sentinel: mskssec1_") && out.contains("GH_TOKEN"),
        "{out}{err}"
    );
    let (ok, _, err) = run(&["secret", "revoke", "--name", "github", "--workspace", "w1"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run(&["secret", "set", "nope", "-t", "x"]);
    assert!(!ok && err.contains("unknown service"), "{err}");
    let (ok, out, err) = run(&["secret", "ls"]);
    // minted values stay warm in the cache until the window ends
    assert!(
        ok && out.contains("api.github.com") && out.contains("open"),
        "{out}{err}"
    );
    // the sentinel never appears in listings
    assert!(!out.contains("mskssec"), "{out}");
    // the daemon holds ciphertext for the workspace; the client opens it
    let ukey = key.to_str().unwrap().to_string();
    let o = Command::new(env!("CARGO_BIN_EXE_msks"))
        .args(["secret", "unlock", "--json"])
        .env("MSKSC_URL", &url)
        .env("MSKSC_IDENTITY_FILE", &ukey)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    // already warm from the mint: nothing is left to unlock
    assert!(o.status.success(), "{out}");
    assert!(out.contains("\"unlocked\":[]"), "{out}");
    let (ok, out, err) = run(&[
        "secret",
        "renew",
        "--name",
        "GH",
        "--workspace",
        "w1",
        "--ttl",
        "600",
    ]);
    assert!(ok && out.contains("renewed"), "{out}{err}");
    let (ok, out, err) = run(&["secret", "audit"]);
    assert!(
        ok && out.lines().next().unwrap().contains("KIND")
            && out.contains("mint")
            && !out.contains('{'),
        "table form: {out}{err}"
    );
    let (ok, out, err) = run(&["--json", "secret", "audit"]);
    assert!(ok && out.contains("\"mint\""), "{out}{err}");
    let (ok, out, err) = run(&["secret", "coverage", "w1", "scoped"]);
    assert!(ok && out.contains("scoped"), "{out}{err}");
    let (ok, _, err) = run(&["secret", "coverage", "w1", "weird"]);
    assert!(
        !ok && err.contains("secret_coverage must be one of"),
        "{err}"
    );
    let (ok, out, _) = run(&["secret", "revoke", "--name", "GH", "--workspace", "w1"]);
    assert!(ok && out.contains("revoked"), "{out}");
    let (ok, out, _) = run(&["secret", "ls"]);
    assert!(ok && !out.contains("api.github.com"), "{out}");
    // the probe row is seeded at startup only when no placeholder exists, but
    // here one existed already at mint time; startup ran first, so it exists
    let (ok, out, err) = run(&["secret", "probe"]);
    assert!(ok && out.contains("secretprobe.msks"), "{out}{err}");
}

#[test]
fn secrets_unlock_after_window() {
    let d = start_env(&[("MSKSD_SECRET_STORE_UNLOCK_TIMEOUT_S", "2".into())]);
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let base = dir.join("b.img");
    Command::new("qemu-img")
        .args(["create", "-f", "qcow2"])
        .arg(&base)
        .arg("8M")
        .output()
        .unwrap();
    std::fs::write(dir.join("vmlinux"), b"k").unwrap();
    let key = dir.join("id_ed25519");
    Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .output()
        .unwrap();
    let run = |a: &[&str]| msks_text(&url, None, None, a);
    let (ok, _, err) = run(&[
        "create",
        "w1",
        "--kernel",
        dir.join("vmlinux").to_str().unwrap(),
        "--rootfs",
        base.to_str().unwrap(),
        "--ssh-key",
        dir.join("id_ed25519.pub").to_str().unwrap(),
    ]);
    assert!(ok, "{err}");
    std::fs::write(dir.join("tok"), "ghp_realvalue\n").unwrap();
    let (ok, _, err) = run(&[
        "secret",
        "mint",
        "--name",
        "GH",
        "--dest",
        "api.github.com",
        "--secret-file",
        dir.join("tok").to_str().unwrap(),
    ]);
    assert!(ok, "{err}");
    std::thread::sleep(Duration::from_millis(2600));
    let (_, out, _) = run(&["secret", "ls"]);
    assert!(out.contains("locked"), "{out}");
    let unlock = |k: &Path| {
        Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(["secret", "unlock", "--json"])
            .env("MSKSC_URL", &url)
            .env("MSKSC_IDENTITY_FILE", k)
            .output()
            .unwrap()
    };
    // a key that is not the recipient leaves the row locked
    let other = dir.join("other");
    Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&other)
        .output()
        .unwrap();
    let o = unlock(&other);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        o.status.success() && out.contains("\"left\":[\"*/GH\"") || out.contains("w1"),
        "{out}"
    );
    assert!(out.contains("\"unlocked\":[]"), "{out}");
    let o = unlock(&key);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        o.status.success() && !out.contains("\"unlocked\":[]"),
        "{out}"
    );
    let (_, out, _) = run(&["secret", "ls"]);
    assert!(out.contains("open"), "{out}");
}

#[test]
fn image_import_by_url() {
    use std::io::{Read, Write};
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks_text(&url, None, None, a);
    let img = make_image(dir, "web", "2.0");
    let body = std::fs::read(&img).unwrap();
    let sum =
        String::from_utf8(Command::new("sha256sum").arg(&img).output().unwrap().stdout).unwrap();
    let sum = sum.split_whitespace().next().unwrap().to_string();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { break };
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(&body);
        }
    });
    let src = format!("http://127.0.0.1:{port}/web.tar");
    // Wrong hash: refused, nothing imported.
    let (ok, _, err) = run(&["image", "import", &src, "--sha256", &"0".repeat(64)]);
    assert!(!ok, "{err}");
    let (_, out, _) = run(&["image", "ls"]);
    assert!(!out.contains("web"), "{out}");
    // Right hash: imported.
    let (ok, out, err) = run(&["image", "import", &src, "--sha256", &sum]);
    assert!(ok, "{err}");
    assert!(out.contains("web"), "{out}");
    let (_, out, _) = run(&["image", "ls"]);
    assert!(out.contains("web"), "{out}");
    // No leftovers in the incoming directory.
    let left: Vec<_> = walk(dir)
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("incoming"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn image_pull_from_a_catalog() {
    use std::io::{Read, Write};
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks_text(&url, None, None, a);
    let img = make_image(dir, "web", "2.0");
    let body = std::fs::read(&img).unwrap();
    let sum =
        String::from_utf8(Command::new("sha256sum").arg(&img).output().unwrap().stdout).unwrap();
    let sum = sum.split_whitespace().next().unwrap().to_string();
    let catalog = format!(
        r#"{{"schema":1,"images":[{{"name":"web","version":"2.0","url":"web.tar","sha256":"{sum}","size":{}}}]}}"#,
        body.len()
    );
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { break };
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let (code, data): (&str, Vec<u8>) = if req.contains("GET /images.json") {
                ("200 OK", catalog.clone().into_bytes())
            } else if req.contains("GET /web.tar") {
                ("200 OK", body.clone())
            } else {
                ("404 Not Found", b"no".to_vec())
            };
            let _ = write!(
                s,
                "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.len()
            );
            let _ = s.write_all(&data);
        }
    });
    let cat = format!("http://127.0.0.1:{port}/images.json");
    let (ok, out, err) = run(&["image", "pull", "--list", "--catalog", &cat]);
    assert!(ok && out.contains("web"), "{out}{err}");
    // Not in the catalog: 404 naming what it has.
    let (ok, _, err) = run(&["image", "pull", "nope", "--catalog", &cat]);
    assert!(!ok && err.contains("web:2.0"), "{err}");
    // Nothing published at the URL: a clear hint.
    let bad = format!("http://127.0.0.1:{port}/missing.json");
    let (ok, _, err) = run(&["image", "pull", "web", "--catalog", &bad]);
    assert!(!ok && err.contains("build-image.sh"), "{err}");
    let (ok, out, err) = run(&["image", "pull", "web:2.0", "--catalog", &cat]);
    assert!(ok, "{err}");
    assert!(out.contains("web"), "{out}");
    let (_, out, _) = run(&["image", "ls"]);
    assert!(out.contains("web"), "{out}");
}

#[test]
fn completion_lists_workspace_names_by_state() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks_text(&url, None, None, a);
    plain_workspace(dir, "alpha", false);
    plain_workspace(dir, "beta", false);
    let (ok, _, err) = run(&["start", "alpha"]);
    assert!(ok, "{err}");
    let names = |f: &str| {
        let (_, out, _) = run(&["__names", f]);
        out.split_whitespace().map(String::from).collect::<Vec<_>>()
    };
    assert_eq!(names("active"), ["alpha"]);
    assert_eq!(names("stopped"), ["beta"]);
    assert_eq!(names("any").len(), 2);
    // The generated script wires the names in after `stop`.
    let (_, script, _) = run(&["completion", "bash"]);
    assert!(script.contains("\"stop\") f=\"active\""), "{script}");
    assert!(script.contains("\"template info\") f=\"images\""), "{script}");
    assert!(script.contains("secret revoke"), "{script}");
    let (_, z, _) = run(&["completion", "zsh"]);
    assert!(z.contains(":workspace:_msks_ws") && z.contains("_msks_images()") && !z.contains(":workspace:_default"));
    let (_, f, _) = run(&["completion", "fish"]);
    assert!(f.contains("__fish_seen_subcommand_from info\" -a \"(msks __names images"), "{f}");
    let (ok, out, _) = run(&["__names", "secrets"]);
    assert!(ok && out.trim() == "probe", "{ok} {out:?}");
}

#[test]
fn logs_shows_the_saved_console_output() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks_text(&url, None, None, a);
    plain_workspace(dir, "alpha", false);
    let (_, out, _) = run(&["--json", "info", "alpha"]);
    let id = serde_json::from_str::<serde_json::Value>(&out).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let vm = dir.join("vms").join(&id);
    std::fs::create_dir_all(&vm).unwrap();
    std::fs::write(vm.join("console.log"), "one\ntwo\nthree\n").unwrap();
    let (ok, out, err) = run(&["logs", "alpha"]);
    assert!(ok, "{err}");
    assert_eq!(out, "one\ntwo\nthree\n");
    let (_, out, _) = run(&["logs", "alpha", "-n", "2"]);
    assert_eq!(out, "two\nthree\n");
    let (ok, _, _) = run(&["logs", "nope"]);
    assert!(!ok);
}

fn walk(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![];
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let q = e.path();
            if q.is_dir() {
                if q.ends_with("incoming") {
                    for f in std::fs::read_dir(&q).into_iter().flatten().flatten() {
                        v.push(f.path());
                    }
                }
                v.extend(walk(&q));
            }
        }
    }
    v
}

#[test]
fn root_import_rebases_a_foreign_overlay() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);
    let img = make_image(dir, "rb", "1.0");
    let (ok, _, err) = run(&["image", "import", img.to_str().unwrap()]);
    assert!(ok, "{err}");
    let (ok, out, err) = run(&["create", "rbw", "--image", "rb"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    let exp = dir.join("root-export.qcow2");
    let (ok, _, err) = run(&["root", "export", "rbw", "-o", exp.to_str().unwrap()]);
    assert!(ok, "{err}");
    // Make it look like it came from a host with the base elsewhere.
    let st = Command::new("qemu-img")
        .args([
            "rebase",
            "-u",
            "-b",
            "/nonexistent/old-base.raw",
            "-F",
            "raw",
        ])
        .arg(&exp)
        .status()
        .unwrap();
    assert!(st.success());
    let (ok, _, err) = run(&["root", "import", "rbw", exp.to_str().unwrap()]);
    assert!(ok, "a foreign overlay is rebased: {err}");
    let live = dir.join("vms").join(&id).join("root.qcow2");
    let info = Command::new("qemu-img")
        .args(["info", "--output=json"])
        .arg(&live)
        .output()
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    let backing = j["full-backing-filename"].as_str().unwrap();
    assert!(
        !backing.contains("nonexistent") && backing.ends_with("rootfs.ext4"),
        "{backing}"
    );
}

// Heavy: the home floor is 2 GiB, so the bundle is 2 GiB. Run by hand.
#[test]
#[ignore]
fn workspace_bundle_and_client_config() {
    let d = start();
    let dir = d.dir.path();
    let base = dir.join("base.img");
    assert!(
        Command::new("qemu-img")
            .args(["create", "-f", "qcow2"])
            .arg(&base)
            .arg("64M")
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::write(dir.join("vmlinux"), b"k").unwrap();
    // No MSKSC_URL: the url comes from a config alias.
    let cfg = dir.join("msks.yaml");
    std::fs::write(
        &cfg,
        format!(
            "daemons:\n  local:\n    socket: {}\n",
            dir.join("s.sock").display()
        ),
    )
    .unwrap();
    let run = |a: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(["--config", cfg.to_str().unwrap(), "--daemon", "local"])
            .args(a)
            .env_remove("MSKSC_URL")
            .env_remove("MSKSC_TOKEN")
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (ok, _, err) = run(&[
        "create",
        "w1",
        "--kernel",
        dir.join("vmlinux").to_str().unwrap(),
        "--rootfs",
        base.to_str().unwrap(),
        "--home-mib",
        "2048",
        "--ssh-key",
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl e2e",
    ]);
    assert!(ok, "{err}");
    let bundle = dir.join("w1.tar");
    let (ok, out, err) = run(&["workspace", "export", "w1", "-o", bundle.to_str().unwrap()]);
    assert!(ok, "{out} {err}");
    let (ok, out, err) = run(&[
        "workspace",
        "import",
        bundle.to_str().unwrap(),
        "--name",
        "fork",
    ]);
    assert!(ok, "{out} {err}");
    let (_, out, _) = run(&["ls"]);
    assert!(out.contains("fork") && out.contains("w1"), "{out}");
}

#[test]
fn image_check_is_offline_layout() {
    let d = tempfile::tempdir().unwrap();
    let a = make_image(d.path(), "chk", "1.0");
    let bin = env!("CARGO_BIN_EXE_msks");
    let o = Command::new(bin)
        .args(["image", "check", a.to_str().unwrap()])
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        o.status.success() && out.contains("layout ok: chk 1.0"),
        "{out}"
    );
    let junk = d.path().join("junk.tar");
    std::fs::write(&junk, b"nope").unwrap();
    let o = Command::new(bin)
        .args(["image", "check", junk.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!o.status.success());
}

#[test]
fn create_without_any_key_generates_one_and_prefers_the_users() {
    let home = tempfile::tempdir().unwrap();
    let run = |extra: &[(&str, &str)], args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_msks"));
        c.args(args)
            .env_remove("MSKSC_PUBKEY_FILE")
            .env_remove("MSKSC_IDENTITY_FILE")
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("cfg"))
            .env("MSKSC_SYSTEM_CONFIG", home.path().join("none.yaml"))
            .env("MSKSC_URL", "unix:///nonexistent/msksd.sock");
        for (k, v) in extra {
            c.env(k, v);
        }
        let o = c.output().unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        )
    };
    // No key anywhere: msks makes its own, says so, and goes on (the daemon is
    // unreachable here, so the create then fails on the network).
    let (ok, err) = run(&[], &["create", "w"]);
    assert!(!ok && err.contains("generated"), "{err}");
    let own = home.path().join("cfg/msks/id_ed25519");
    assert!(own.is_file() && home.path().join("cfg/msks/id_ed25519.pub").is_file());
    let (_, err) = run(&[], &["create", "w"]);
    assert!(!err.contains("generated"), "second run reuses it: {err}");
    // The user's own ~/.ssh key is preferred to the dedicated one.
    let ssh = home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    let st = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(ssh.join("id_ed25519"))
        .status()
        .unwrap();
    assert!(st.success());
    let (_, err) = run(&[], &["create", "w"]);
    assert!(!err.contains("generated") && !err.contains("passphrase"), "{err}");
    // A named public key file that is missing is its own named error.
    let (ok, err) = run(
        &[("MSKSC_PUBKEY_FILE", "/nonexistent/k.pub")],
        &["create", "w"],
    );
    assert!(!ok && err.contains("pubkey_file"), "{err}");
    // With a key the refusal is gone (the daemon is unreachable: a different error).
    let key = home.path().join("k.pub");
    std::fs::write(
        &key,
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl x\n",
    )
    .unwrap();
    let (ok, err) = run(
        &[("MSKSC_PUBKEY_FILE", key.to_str().unwrap())],
        &["create", "w"],
    );
    assert!(!ok && !err.contains("no identity configured"), "{err}");
}

// ---- Parity tests: the same inputs and expected results as the original's
// ---- `test_clone_api.py` (see docs/test-parity.md), over the raw HTTP API.

/// One raw API call over the daemon's unix socket: (status, JSON body).
fn api(dir: &Path, method: &str, path: &str, body: Option<&str>) -> (u16, serde_json::Value) {
    let mut c = Command::new("curl");
    c.args(["-s", "-w", "\n%{http_code}", "--unix-socket"])
        .arg(dir.join("s.sock"))
        .args(["-X", method, "-H", "content-type: application/json"]);
    if let Some(b) = body {
        c.args(["-d", b]);
    }
    c.arg(format!("http://localhost{path}"));
    let o = c.output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    let (b, code) = text.rsplit_once('\n').unwrap();
    let v = serde_json::from_str(b).unwrap_or(serde_json::Value::Null);
    (code.trim().parse().unwrap(), v)
}

/// Kill this test's leftover VMMs only: a bare `pkill -x fake-ch` also
/// takes down the VMs of every test running beside it.
fn kill_vmms_of(dir: &Path) {
    let pat = format!("fake-ch.*{}", dir.display());
    let _ = Command::new("pkill").args(["-f", &pat]).status();
}

/// The live VMM's pid for a workspace (fake-ch here), from its pid file.
fn vmm_pid(dir: &Path, id: &str) -> u32 {
    std::fs::read_to_string(dir.join("vms").join(id).join("vmm.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn status_of(dir: &Path, id: &str) -> String {
    let (c, v) = api(dir, "GET", &format!("/api/v1/workspaces/{id}"), None);
    assert_eq!(c, 200, "{v}");
    v["status"].as_str().unwrap_or_default().to_string()
}

/// The status watcher: a VMM that dies under a running row turns the row
/// `stopped` (and publishes it), and start works again afterwards.
#[test]
fn status_follows_a_vmm_that_died() {
    let d = start_env(&[("MSKSD_EVENT_POLL_S", "0.2".into())]);
    let dir = d.dir.path();
    let id = plain_workspace(dir, "dies", false);
    let (c, v) = api(dir, "POST", &format!("/api/v1/workspaces/{id}/start"), Some("{}"));
    assert_eq!(c, 200, "{v}");
    assert_eq!(status_of(dir, &id), "running");
    let pid = vmm_pid(dir, &id);
    assert!(Command::new("kill").args(["-9", &pid.to_string()]).status().unwrap().success());
    let t = Instant::now();
    while status_of(dir, &id) != "stopped" {
        assert!(t.elapsed() < Duration::from_secs(5), "row still {}", status_of(dir, &id));
        std::thread::sleep(Duration::from_millis(100));
    }
    let (c, v) = api(dir, "POST", &format!("/api/v1/workspaces/{id}/start"), Some("{}"));
    assert_eq!(c, 200, "{v}");
    assert_eq!(status_of(dir, &id), "running");
    let (c, _) = api(dir, "POST", &format!("/api/v1/workspaces/{id}/stop"), Some("{}"));
    assert_eq!(c, 200);
}

/// A daemon restarted after its VMs died (host reboot) settles the rows
/// before it serves: no poll needed (the interval here is an hour).
#[test]
fn a_restarted_daemon_does_not_list_dead_vms_running() {
    let mut d = start_env(&[("MSKSD_EVENT_POLL_S", "3600".into())]);
    let id = plain_workspace(d.dir.path(), "reboot", false);
    let (c, v) = api(d.dir.path(), "POST", &format!("/api/v1/workspaces/{id}/start"), Some("{}"));
    assert_eq!(c, 200, "{v}");
    let pid = vmm_pid(d.dir.path(), &id);
    // The host goes down: daemon and VMM die without a stop.
    let _ = d.child.kill();
    let _ = d.child.wait();
    assert!(Command::new("kill").args(["-9", &pid.to_string()]).status().unwrap().success());
    std::thread::sleep(Duration::from_millis(200));
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::mem::replace(&mut d.dir, tmp);
    let _ = std::fs::remove_file(dir.path().join("s.sock"));
    let d2 = start_in(dir, &[("MSKSD_EVENT_POLL_S", "3600".into())]);
    // The CA file is left from the first daemon, so start_in's wait proves
    // less here: wait until the API answers. With an hour between polls only
    // the startup pass can have settled the row.
    let t = Instant::now();
    while api(d2.dir.path(), "GET", "/api/v1/health", None).0 != 200 {
        assert!(t.elapsed() < Duration::from_secs(10), "the restarted daemon never answered");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(status_of(d2.dir.path(), &id), "stopped");
}

const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl operator@laptop";

/// A kernel stub and a small qcow2 base in the daemon's directory (made once).
fn base_files(dir: &Path) -> (String, String) {
    let (k, r) = (dir.join("vmlinux"), dir.join("base.img"));
    if !r.exists() {
        assert!(
            Command::new("qemu-img")
                .args(["create", "-f", "qcow2"])
                .arg(&r)
                .arg("64M")
                .output()
                .unwrap()
                .status
                .success()
        );
        std::fs::write(&k, b"k").unwrap();
    }
    (k.display().to_string(), r.display().to_string())
}

/// A source workspace with both disks present (small files).
fn clone_source(dir: &Path, name: &str, extra: &str) -> serde_json::Value {
    let (k, r) = base_files(dir);
    let body = format!(
        r#"{{"name":"{name}","kernel":"{k}","rootfs":"{r}","ssh_pubkey":"{PUBKEY}"{extra}}}"#
    );
    let (code, row) = api(dir, "POST", "/api/v1/workspaces", Some(&body));
    assert_eq!(code, 201, "{row}");
    let id = row["id"].as_str().unwrap();
    let ov = dir.join("vms").join(id).join("root.qcow2");
    std::fs::create_dir_all(ov.parent().unwrap()).unwrap();
    std::fs::write(&ov, b"overlay-bytes").unwrap();
    std::fs::create_dir_all(dir.join("volumes")).unwrap();
    std::fs::write(
        dir.join("volumes").join(format!("{id}.ext4")),
        b"volume-bytes",
    )
    .unwrap();
    row
}

#[test]
fn parity_create_refuses_bad_allowlist() {
    let d = start();
    let dir = d.dir.path();
    let (k, r) = base_files(dir);
    let body = format!(
        r#"{{"name":"bad","kernel":"{k}","rootfs":"{r}","egress_allowlist":["two words"]}}"#
    );
    let (code, v) = api(dir, "POST", "/api/v1/workspaces", Some(&body));
    assert_eq!(code, 400, "{v}");
    assert!(v["detail"].as_str().unwrap().contains("two words"), "{v}");
}

#[test]
fn parity_clone_copies_both_disks_and_row() {
    let d = start();
    let dir = d.dir.path();
    let row = clone_source(
        dir,
        "src",
        r##","egress_mode":"static","egress_allowlist":[".debian.org"],"user_data":"#!/bin/sh\necho seeded","user":"alice","cpus":4,"mem_mib":4096"##,
    );
    let sid = row["id"].as_str().unwrap();
    let (code, fresh) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{sid}/clone"),
        Some(r#"{"name":"task-42"}"#),
    );
    assert_eq!(code, 201, "{fresh}");
    assert_ne!(fresh["id"], row["id"]);
    assert_eq!(fresh["name"], "task-42");
    assert_eq!(fresh["status"], "created");
    for f in [
        "kernel",
        "initrd",
        "rootfs",
        "cmdline",
        "cpus",
        "mem_mib",
        "root_mib",
        "home_mib",
        "image_hash",
        "egress",
        "egress_mode",
        "user_data",
        "login_user",
        "timezone",
        "mounts",
    ] {
        assert_eq!(fresh[f], row[f], "{f}");
    }
    assert_eq!(fresh["egress_allowlist"], serde_json::json!([]));
    let (a, b) = (
        row["ssh_pubkey"].as_str().unwrap(),
        fresh["ssh_pubkey"].as_str().unwrap(),
    );
    assert_eq!(
        a.split_whitespace().take(2).collect::<Vec<_>>(),
        b.split_whitespace().take(2).collect::<Vec<_>>()
    );
    assert!(b.ends_with("msks-client:task-42"), "{b}");
    let fid = fresh["id"].as_str().unwrap();
    let read = |p: std::path::PathBuf| std::fs::read(p).unwrap();
    assert_eq!(
        read(dir.join("vms").join(fid).join("root.qcow2")),
        b"overlay-bytes"
    );
    assert_eq!(
        read(dir.join("volumes").join(format!("{fid}.ext4"))),
        b"volume-bytes"
    );
    assert_eq!(
        read(dir.join("vms").join(sid).join("root.qcow2")),
        b"overlay-bytes"
    );
    assert!(!dir.join("vms").join(fid).join("seed.img").exists());
    assert_eq!(fresh["user_data"], "#!/bin/sh\necho seeded");
}

#[test]
fn parity_clone_refusals() {
    let d = start();
    let dir = d.dir.path();
    let row = clone_source(dir, "src", "");
    let sid = row["id"].as_str().unwrap();
    let url = format!("/api/v1/workspaces/{sid}/clone");
    // A taken name: 409 "workspace exists".
    let (c1, _) = api(dir, "POST", &url, Some(r#"{"name":"fork"}"#));
    assert_eq!(c1, 201);
    let (c2, v) = api(dir, "POST", &url, Some(r#"{"name":"fork"}"#));
    assert_eq!(
        (c2, v["detail"].as_str().unwrap()),
        (409, "workspace exists")
    );
    // An unknown source: 404.
    let (c, _) = api(
        dir,
        "POST",
        "/api/v1/workspaces/nobody/clone",
        Some(r#"{"name":"fork2"}"#),
    );
    assert_eq!(c, 404);
    // Names ride the create grammar; a missing name is a schema refusal too.
    for bad in ["", "-lead", "Upper", &"a".repeat(65), "under_score"] {
        let (c, _) = api(dir, "POST", &url, Some(&format!(r#"{{"name":"{bad}"}}"#)));
        assert_eq!(c, 422, "{bad}");
    }
    let (c, _) = api(dir, "POST", &url, Some("{}"));
    assert_eq!(c, 422);
    // A source whose volume file is missing is named, not silently blank.
    std::fs::remove_file(dir.join("volumes").join(format!("{sid}.ext4"))).unwrap();
    let (c, v) = api(dir, "POST", &url, Some(r#"{"name":"nofile"}"#));
    assert!(c >= 500 || c == 409, "{c} {v}");
    assert!(v["detail"].as_str().unwrap().contains("missing"), "{v}");
}

#[test]
fn parity_clone_allowlist_leaves_or_copies() {
    let d = start();
    let dir = d.dir.path();
    let row = clone_source(
        dir,
        "src",
        r#","egress_mode":"static","egress_allowlist":[".debian.org"]"#,
    );
    let sid = row["id"].as_str().unwrap();
    let url = format!("/api/v1/workspaces/{sid}/clone");
    let (c, fresh) = api(dir, "POST", &url, Some(r#"{"name":"fork"}"#));
    assert_eq!(c, 201, "{fresh}");
    assert_eq!(fresh["egress_mode"], "static");
    assert_eq!(fresh["egress_allowlist"], serde_json::json!([]));
    assert_eq!(row["egress_allowlist"], serde_json::json!([".debian.org"]));
    let (c, copied) = api(
        dir,
        "POST",
        &url,
        Some(r#"{"name":"fork2","copy_allowlist":true}"#),
    );
    assert_eq!(c, 201, "{copied}");
    assert_eq!(
        copied["egress_allowlist"],
        serde_json::json!([".debian.org"])
    );
}

// ---- test_proxy_api.py (create/refuse/duplicates/listing/delete) ----

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn plain_workspace(dir: &Path, name: &str, egress: bool) -> String {
    let (k, r) = base_files(dir);
    let body = format!(r#"{{"name":"{name}","kernel":"{k}","rootfs":"{r}","egress":{egress}}}"#);
    let (c, v) = api(dir, "POST", "/api/v1/workspaces", Some(&body));
    assert_eq!(c, 201, "{v}");
    v["id"].as_str().unwrap().to_string()
}

/// New workspaces are closed with the `balanced` preset allowed, unless the
/// request says otherwise; `egress allow` adds hosts and keeps the rest.
#[test]
fn new_workspaces_are_closed_with_the_balanced_list() {
    let d = start_env(&[("MSKSD_EGRESS_DEFAULT", "balanced".into())]);
    let dir = d.dir.path();
    let (k, r) = base_files(dir);
    let post = |extra: &str| {
        let name = format!("n{}", extra.len());
        let body = format!(r#"{{"name":"{name}","kernel":"{k}","rootfs":"{r}","egress":true{extra}}}"#);
        let (c, v) = api(dir, "POST", "/api/v1/workspaces", Some(&body));
        assert_eq!(c, 201, "{v}");
        (name, v)
    };
    let url = format!("unix://{}", dir.join("s.sock").display());
    let (name, v) = post("");
    assert_eq!(v["egress_mode"], "static", "{v}");
    let list = v["egress_allowlist"].as_array().unwrap();
    assert!(list.iter().any(|h| h == "api.anthropic.com") && list.iter().any(|h| h == "github.com"), "{v}");
    let (ok, out, err) = msks(&url, None, None, &["egress", "allow", &name, "example.org"]);
    assert!(ok, "{err}");
    assert!(out.contains("example.org") && out.contains("api.anthropic.com"), "{out}");
    // Asking for a mode (or a list) is respected as given.
    let (_, v) = post(r#","egress_mode":"allow""#);
    assert_eq!(v["egress_mode"], "allow", "{v}");
    let (_, v) = post(r#","egress_allowlist":["only.test"]"#);
    assert_eq!(v["egress_allowlist"], serde_json::json!(["only.test"]), "{v}");
}

#[test]
fn parity_proxy_api_create_forward_on_a_stopped_workspace() {
    let d = start();
    let dir = d.dir.path();
    let wid = plain_workspace(dir, "ws-a", true);
    let body = format!(
        r#"{{"direction":"forward","listen_port":{},"target_port":22}}"#,
        free_port()
    );
    let (c, row) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{wid}/proxies"),
        Some(&body),
    );
    assert_eq!(c, 200, "{row}");
    // KNOWN DIVERGENCE (docs/test-parity.md): the original answers "listening"
    // here (its listener dials through an ssh holder and refuses each
    // connection until the workspace runs); msksd dials the guest's address
    // itself, so without a running guest the row is "failed" with a reason.
    assert_eq!(row["status"], "failed", "{row}");
    assert!(
        row["reason"]
            .as_str()
            .unwrap()
            .contains("no running network"),
        "{row}"
    );
    assert_eq!(row["listen_host"], "127.0.0.1");
    assert!(row["target_host"].is_null(), "{row}");
    let (_, listed) = api(
        dir,
        "GET",
        &format!("/api/v1/workspaces/{wid}/proxies"),
        None,
    );
    assert_eq!(listed[0]["status"], "failed");
}

#[test]
fn parity_proxy_api_refusals() {
    let d = start();
    let dir = d.dir.path();
    // A workspace without a NIC: 400 naming it.
    let plain = plain_workspace(dir, "ws-plain", false);
    let (c, v) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{plain}/proxies"),
        Some(r#"{"direction":"forward","listen_port":2201,"target_port":22}"#),
    );
    assert_eq!(c, 400, "{v}");
    assert!(v["detail"].as_str().unwrap().contains("no NIC"), "{v}");

    let wid = plain_workspace(dir, "ws-shape", true);
    let url = format!("/api/v1/workspaces/{wid}/proxies");
    // A forward row may carry a target host.
    let (c, v) = api(
        dir,
        "POST",
        &url,
        Some(&format!(
            r#"{{"direction":"forward","listen_port":{},"target_port":22,"target_host":"db.internal"}}"#,
            free_port()
        )),
    );
    assert_eq!(c, 200, "{v}");
    assert_eq!(v["target_host"], "db.internal");
    // A remote row names no daemon-side listen host.
    let (c, v) = api(
        dir,
        "POST",
        &url,
        Some(
            r#"{"direction":"remote","listen_port":9200,"target_port":9200,"listen_host":"127.0.0.1"}"#,
        ),
    );
    assert_eq!(c, 400, "{v}");
    assert!(v["detail"].as_str().unwrap().contains("listen_host"), "{v}");
    // Schema refusals: bad direction, port 0.
    let (c, _) = api(
        dir,
        "POST",
        &url,
        Some(r#"{"direction":"sideways","listen_port":1,"target_port":1}"#),
    );
    assert_eq!(c, 422);
    let (c, _) = api(
        dir,
        "POST",
        &url,
        Some(r#"{"direction":"remote","listen_port":0,"target_port":1}"#),
    );
    assert_eq!(c, 422);
}

#[test]
fn parity_proxy_api_duplicate_binds_and_delete() {
    let d = start();
    let dir = d.dir.path();
    let first = plain_workspace(dir, "ws-one", true);
    let second = plain_workspace(dir, "ws-two", true);
    let port = free_port();
    let body = format!(r#"{{"direction":"forward","listen_port":{port},"target_port":22}}"#);
    let (c, created) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{first}/proxies"),
        Some(&body),
    );
    assert_eq!(c, 200, "{created}");
    // A forward bind is daemon-wide: the identical spec returns the standing row.
    let (c, dup) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{second}/proxies"),
        Some(&body),
    );
    assert_eq!(c, 200, "{dup}");
    assert_eq!(dup["id"], created["id"]);
    // A different spec on the same bind: 409.
    let other = format!(r#"{{"direction":"forward","listen_port":{port},"target_port":80}}"#);
    let (c, _) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{second}/proxies"),
        Some(&other),
    );
    assert_eq!(c, 409);
    // A remote bind is its own tap: the same port elsewhere is another listener.
    let rem = format!(r#"{{"direction":"remote","listen_port":{port},"target_port":22}}"#);
    let (c, _) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{second}/proxies"),
        Some(&rem),
    );
    assert_eq!(c, 200);
    let rem2 = format!(r#"{{"direction":"remote","listen_port":{port},"target_port":80}}"#);
    let (c, _) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{second}/proxies"),
        Some(&rem2),
    );
    assert_eq!(c, 409);
    // Daemon-wide listing and delete.
    let third = plain_workspace(dir, "ws-rm", true);
    let (c, row) = api(
        dir,
        "POST",
        &format!("/api/v1/workspaces/{third}/proxies"),
        Some(r#"{"direction":"remote","listen_port":9200,"target_port":9200,"label":"es"}"#),
    );
    assert_eq!(c, 200, "{row}");
    let (_, all) = api(dir, "GET", "/api/v1/proxies", None);
    assert!(
        all.as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == row["id"] && r["label"] == "es"),
        "{all}"
    );
    let (c, _) = api(
        dir,
        "DELETE",
        &format!("/api/v1/workspaces/{third}/proxies/999"),
        None,
    );
    assert_eq!(c, 404);
    let pid = row["id"].as_i64().unwrap();
    let (c, _) = api(
        dir,
        "DELETE",
        &format!("/api/v1/workspaces/{third}/proxies/{pid}"),
        None,
    );
    assert!(c == 200 || c == 204, "{c}");
    let (_, all) = api(
        dir,
        "GET",
        &format!("/api/v1/workspaces/{third}/proxies"),
        None,
    );
    assert_eq!(all, serde_json::json!([]));
}

// ---- test_console_api.py / test_forward_api.py: the websocket refusals.
// ---- A bare RFC 6455 client over TCP (the token rides the Authorization header).

/// Connect over TLS (the daemon's own CA) and send the upgrade request.
fn ws_connect(
    d: &Daemon,
    path: &str,
    bearer: Option<&str>,
) -> rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream> {
    use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
    use std::io::Write;
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(d.dir.path().join("msks-ca.pem")).unwrap() {
        roots.add(c.unwrap()).unwrap();
    }
    #[allow(deprecated)]
    let cfg = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let conn = rustls::ClientConnection::new(
        std::sync::Arc::new(cfg),
        ServerName::try_from("127.0.0.1").unwrap(),
    )
    .unwrap();
    let tcp = std::net::TcpStream::connect(("127.0.0.1", d.port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut s = rustls::StreamOwned::new(conn, tcp);
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{auth}\r\n",
        d.port
    )
    .unwrap();
    s
}

/// Connect, handshake, and return the first frame's close (code, reason).
fn ws_close_of(d: &Daemon, path: &str, bearer: Option<&str>) -> (u16, String) {
    use std::io::Read;
    let mut s = ws_connect(d, path, bearer);
    let mut all = vec![];
    let mut buf = [0u8; 4096];
    let split = |all: &[u8]| all.windows(4).position(|w| w == b"\r\n\r\n");
    loop {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                all.extend_from_slice(&buf[..n]);
                if let Some(i) = split(&all) {
                    let rest = &all[i + 4..];
                    if rest.len() >= 2 && rest.len() >= 2 + (rest[1] & 0x7f) as usize {
                        break;
                    }
                }
            }
        }
    }
    let i =
        split(&all).unwrap_or_else(|| panic!("handshake: got {:?}", String::from_utf8_lossy(&all)));
    let head = String::from_utf8_lossy(&all[..i]).into_owned();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    let f = &all[i + 4..];
    assert_eq!(f[0] & 0x0f, 8, "a close frame first: {f:?}");
    let len = (f[1] & 0x7f) as usize;
    let code = u16::from_be_bytes([f[2], f[3]]);
    (code, String::from_utf8_lossy(&f[4..2 + len]).into_owned())
}

/// A client gone without a FIN never answers a ping: the daemon drops its
/// events socket (and with it any egress decider registration) after the
/// ping interval plus the timeout, like the original's uvicorn.
#[test]
fn a_silent_events_client_is_dropped() {
    use std::io::Read;
    let d = start_env(&[
        ("MSKSD_WS_PING_INTERVAL_S", "0.2".into()),
        ("MSKSD_WS_PING_TIMEOUT_S", "0.2".into()),
    ]);
    let mut s = ws_connect(&d, "/api/v1/events", Some("boot-token"));
    let t0 = std::time::Instant::now();
    let mut all = vec![];
    let mut buf = [0u8; 4096];
    // Read (never answer) until the daemon hangs up; the read timeout is 10 s.
    loop {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => all.extend_from_slice(&buf[..n]),
        }
    }
    let took = t0.elapsed();
    assert!(took < Duration::from_secs(5), "still open after {took:?}");
    let i = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    assert!(all.starts_with(b"HTTP/1.1 101"), "{:?}", String::from_utf8_lossy(&all));
    assert_eq!(all.get(i + 4), Some(&0x89), "a ping first: {:?}", &all[i + 4..]);
}

/// `msks ssh` without ssh: the real client, the real daemon and the real guest
/// agent (behind fake-ch's vsock proxy), running on this host.
#[test]
fn shell_runs_commands_through_the_guest_agent() {
    let d = start();
    let dir = d.dir.path();
    let me = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();
    plain_workspace(dir, "agentws", true);
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(args)
            .env("MSKSC_URL", format!("unix://{}", dir.join("s.sock").display()))
            .env("MSKSC_PUBKEY_FILE", test_pubkey())
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    // Stopped: the agent is unreachable and the error says so.
    let (code, _, err) = run(&["ssh", "agentws", "-l", &me, "--", "true"]);
    assert_ne!(code, 0);
    assert!(err.contains("guest agent"), "{err}");
    let (code, _, err) = run(&["start", "agentws"]);
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = run(&["ssh", "agentws", "-l", &me, "--", "echo", "hola;", "exit", "3"]);
    assert_eq!((code, out.as_str()), (3, "hola\n"), "{err}");
    let (code, out, _) = run(&["ssh", "agentws", "-l", &me, "-T", "echo $HOME >&2; echo out"]);
    assert_eq!((code, out.as_str()), (0, "out\n"));
    // `msks cp` (docker cp style): tar built and unpacked by msks itself, the
    // agent doing its side as the named user. Guest and host share this
    // filesystem here, so both ends are plain directories.
    let src = dir.join("cpsrc");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("a.txt"), "A").unwrap();
    std::fs::write(src.join("sub/b.txt"), "B").unwrap();
    let (into, flat) = (dir.join("cpinto"), dir.join("cpflat"));
    std::fs::create_dir(&into).unwrap();
    let ws = |p: &std::path::Path| format!("{me}@agentws:{}", p.display());
    let (code, _, err) = run(&["cp", src.to_str().unwrap(), &ws(&into)]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(into.join("cpsrc/sub/b.txt")).unwrap(), "B");
    let (code, _, err) = run(&["cp", &format!("{}/", src.display()), &format!("{}/", ws(&flat))]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(flat.join("a.txt")).unwrap(), "A");
    let back = dir.join("back.txt");
    let (code, _, err) = run(&["cp", &ws(&flat.join("a.txt")), back.to_str().unwrap()]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&back).unwrap(), "A");
    let (code, _, err) = run(&["cp", &ws(&flat), &format!("{}/", dir.join("backdir").display())]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(dir.join("backdir/cpflat/sub/b.txt")).unwrap(), "B");
    let (code, _, err) = run(&["cp", &ws(&dir.join("nope")), back.to_str().unwrap()]);
    assert_ne!(code, 0);
    assert!(err.contains("nope"), "{err}");
    let (code, _, err) = run(&["ssh", "agentws", "-A", "ls"]);
    assert_ne!(code, 0);
    assert!(err.contains("no longer uses ssh"), "{err}");
    // `msks skills`: the store on the host, then `load` copies over the agent
    // (staged in /tmp, then moved into the agent's skills directory under $HOME).
    let store = dir.join("skillstore/agent-skills");
    std::fs::create_dir_all(dir.join("sk/my-skill")).unwrap();
    std::fs::write(dir.join("sk/my-skill/SKILL.md"), "---\nname: my-skill\ndescription: does things\n---\n").unwrap();
    std::fs::write(dir.join("sk/my-skill/extra.txt"), "E").unwrap();
    let skills = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(args)
            .env("MSKSC_URL", format!("unix://{}", dir.join("s.sock").display()))
            .env("MSKSC_PUBKEY_FILE", test_pubkey())
            .env("MSKSC_AGENT_USER", &me)
            .env("MSKSC_SKILLS_STORE", &store)
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (code, out, _) = skills(&["skills", "ls"]);
    assert!(code == 0 && out.contains("No skills found"), "{out}");
    let (code, out, err) = skills(&["skills", "add", dir.join("sk").to_str().unwrap()]);
    assert!(code == 0 && out.contains("Added skill my-skill"), "{out}{err}");
    let (_, out, _) = skills(&["skills", "ls"]);
    assert!(out.contains("SKILL") && out.contains("my-skill"), "{out}");
    let (code, _, err) = skills(&["skills", "load", "agentws", "--agent", "nope"]);
    assert_ne!(code, 0);
    assert!(err.contains("no skills directory"), "{err}");
    let (code, _, err) = skills(&["skills", "load", "agentws", "ghost"]);
    assert_ne!(code, 0);
    assert!(err.contains("ghost"), "{err}");
    // The guest here shares this filesystem and the user's real $HOME is not
    // writable, so the final move may fail; the copy over the agent is what
    // this checks (the move, ls and rm have unit tests with a fake $HOME).
    let _ = skills(&["skills", "load", "agentws", "--agent", "claude"]);
    let staged = std::path::Path::new("/tmp/.msks-skill-stage/my-skill/extra.txt");
    assert_eq!(std::fs::read_to_string(staged).unwrap_or_default(), "E");
    let _ = std::fs::remove_dir_all("/tmp/.msks-skill-stage");
    let (code, out, _) = skills(&["skills", "rm", "--force", "my-skill"]);
    assert!(code == 0 && out.contains("Removed skill my-skill"), "{out}");
    // Persistent session: the first terminal detaches with its key (0x1c, the
    // default), the session (a `cat` on a pty) keeps running and is listed,
    // and a second terminal reattaches, types, and ends it with Ctrl-D.
    let piped = |args: &[&str], input: &[u8]| {
        use std::io::Write;
        use std::process::Stdio;
        let mut c = Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(args)
            .env("MSKSC_URL", format!("unix://{}", dir.join("s.sock").display()))
            .env("MSKSC_PUBKEY_FILE", test_pubkey())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        let o = c.wait_with_output().unwrap();
        (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    };
    let (code, _, err) = piped(&["ssh", "agentws", "-l", &me, "-t", "--session", "e2e", "--detach-keys", "C-\\", "--", "cat"], b"hi\n\x1c");
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("detached"), "{err}");
    let (code, out, err) = run(&["agent", "ls"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("e2e"), "the session is still there: {out}");
    let (code, out, err) = piped(&["ssh", "agentws", "-l", &me, "-t", "--session", "e2e", "--attach-only"], b"there\n\x04");
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("there"), "{out:?}");
    let (code, _, err) = piped(&["ssh", "agentws", "-l", &me, "-t", "--session", "e2e", "--attach-only"], b"");
    assert_ne!(code, 0);
    assert!(err.contains("no session"), "{err}");
    kill_vmms_of(dir);
}

#[test]
fn parity_console_api_refusals() {
    let d = start_env(&[("MSKSD_CONSOLE_WAIT_TIMEOUT_S", "0.5".into())]);
    let dir = d.dir.path();
    let wid = plain_workspace(dir, "ws-c", true);
    let path = format!("/api/v1/workspaces/{wid}/console");
    assert_eq!(ws_close_of(&d, &path, Some("x")).0, 4401);
    assert_eq!(
        ws_close_of(&d, "/api/v1/workspaces/nope/console", Some("boot-token")).0,
        4404
    );
    // The console of a workspace that is not running is unreachable.
    assert_eq!(ws_close_of(&d, &path, Some("boot-token")).0, 4501);
}

#[test]
fn parity_forward_api_refusals() {
    let d = start();
    let dir = d.dir.path();
    let wid = plain_workspace(dir, "ws-f", true);
    let p = |port: &str| format!("/api/v1/workspaces/{wid}/forward/{port}");
    assert_eq!(ws_close_of(&d, &p("22"), None).0, 4401);
    assert_eq!(ws_close_of(&d, &p("22"), Some("nope")).0, 4401);
    // The token travels in the Authorization header only.
    assert_eq!(
        ws_close_of(&d, &format!("{}?token=boot-token", p("22")), None).0,
        4401
    );
    assert_eq!(
        ws_close_of(&d, "/api/v1/workspaces/nope/forward/22", Some("boot-token")).0,
        4404
    );
    let (c, r) = ws_close_of(&d, &p("notaport"), Some("boot-token"));
    assert_eq!(c, 4400);
    assert!(r.contains("port must be an integer"), "{r}");
    let (c, r) = ws_close_of(&d, &p("70000"), Some("boot-token"));
    assert_eq!(c, 4400);
    assert!(r.contains("out of range"), "{r}");
    // No NIC: named.
    let plain = plain_workspace(dir, "ws-plain", false);
    let (c, r) = ws_close_of(
        &d,
        &format!("/api/v1/workspaces/{plain}/forward/22"),
        Some("boot-token"),
    );
    assert_eq!(c, 4501);
    assert!(r.contains("no NIC"), "{r}");
    // A workspace with a NIC but no live attachment: refused, 4501.
    let (c, _) = ws_close_of(&d, &p("22"), Some("boot-token"));
    assert_eq!(c, 4501);
}

// ---- test_api.py: health, auth, tokens, validation, ssh-key (same inputs and
// ---- expected results as the original), over TLS with Bearer tokens.

/// One API call over the daemon's TLS port with an optional Bearer token.
fn api_tcp(
    d: &Daemon,
    method: &str,
    path: &str,
    body: Option<&str>,
    auth: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut c = Command::new("curl");
    c.args(["-s", "-w", "\n%{http_code}", "--cacert"])
        .arg(d.dir.path().join("msks-ca.pem"))
        .args(["-X", method, "-H", "content-type: application/json"]);
    if let Some(a) = auth {
        c.args(["-H", &format!("Authorization: {a}")]);
    }
    if let Some(b) = body {
        c.args(["-d", b]);
    }
    c.arg(format!("https://127.0.0.1:{}{path}", d.port));
    let o = c.output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    let (b, code) = text.rsplit_once('\n').unwrap();
    (
        code.trim().parse().unwrap(),
        serde_json::from_str(b).unwrap_or(serde_json::Value::Null),
    )
}

const BOOT: &str = "Bearer boot-token";

#[test]
fn parity_api_health_is_public_and_names_the_machine() {
    let d = start();
    let (c, v) = api_tcp(&d, "GET", "/api/v1/health", None, None);
    assert_eq!((c, v["status"].as_str()), (200, Some("ok")));
    let m = Command::new("uname").arg("-m").output().unwrap();
    assert_eq!(v["machine"], String::from_utf8_lossy(&m.stdout).trim());
}

#[test]
fn parity_api_auth_required_and_token_admin() {
    let d = start();
    for a in [None, Some("Bearer nope"), Some("weird")] {
        let (c, _) = api_tcp(&d, "GET", "/api/v1/tokens", None, a);
        assert_eq!(c, 401, "{a:?}");
    }
    let (c, made) = api_tcp(
        &d,
        "POST",
        "/api/v1/tokens",
        Some(r#"{"name":"cli"}"#),
        Some(BOOT),
    );
    assert_eq!(c, 201, "{made}");
    let plain = made["token"].as_str().unwrap().to_string();
    let (c, _) = api_tcp(&d, "GET", "/api/v1/tokens", None, Some(BOOT));
    assert_eq!(c, 200);
    let id = made["id"].as_i64().unwrap();
    let (c, _) = api_tcp(
        &d,
        "DELETE",
        &format!("/api/v1/tokens/{id}"),
        None,
        Some(BOOT),
    );
    assert_eq!(c, 200);
    let (c, _) = api_tcp(&d, "DELETE", "/api/v1/tokens/999", None, Some(BOOT));
    assert_eq!(c, 404);
    let (c, _) = api_tcp(
        &d,
        "GET",
        "/api/v1/workspaces",
        None,
        Some(&format!("Bearer {plain}")),
    );
    assert_eq!(c, 401);
    let (c, _) = api_tcp(&d, "GET", "/api/v1/workspaces", None, Some(BOOT));
    assert_eq!(c, 200);
}

#[test]
fn parity_api_workspace_validation_and_ssh_key() {
    let d = start();
    let dir = d.dir.path();
    // A kernel without a rootfs and no catalog image: a semantic 400.
    let (c, v) = api(
        dir,
        "POST",
        "/api/v1/workspaces",
        Some(r#"{"name":"x","kernel":"/k"}"#),
    );
    assert_eq!(c, 400, "{v}");
    assert!(v["detail"].as_str().unwrap().contains("required"), "{v}");

    // The ssh-key answer is exactly the seven fields.
    let row = clone_source(dir, "ws-five", "");
    let id = row["id"].as_str().unwrap();
    let (c, key) = api(
        dir,
        "GET",
        &format!("/api/v1/workspaces/{id}/ssh-key"),
        None,
    );
    assert_eq!(c, 200, "{key}");
    let mut got: Vec<&String> = key.as_object().unwrap().keys().collect();
    got.sort();
    assert_eq!(
        got,
        [
            "created_at",
            "disk_epoch",
            "id",
            "name",
            "public_key",
            "seed_epoch",
            "user"
        ]
    );

    // A keyless create stores no key; the key endpoint says so.
    let (k, r) = base_files(dir);
    let (c, made) = api(
        dir,
        "POST",
        "/api/v1/workspaces",
        Some(&format!(
            r#"{{"name":"ws-id","kernel":"{k}","rootfs":"{r}"}}"#
        )),
    );
    assert_eq!(c, 201, "{made}");
    assert!(made["ssh_pubkey"].is_null());
    let kid = made["id"].as_str().unwrap();
    let (c, v) = api(
        dir,
        "GET",
        &format!("/api/v1/workspaces/{kid}/ssh-key"),
        None,
    );
    assert_eq!(c, 404);
    assert!(
        v["detail"].as_str().unwrap().contains("no ssh identity"),
        "{v}"
    );

    // The key fetch is token-gated; a missing workspace is a different 404.
    let (c, _) = api_tcp(
        &d,
        "GET",
        &format!("/api/v1/workspaces/{kid}/ssh-key"),
        None,
        None,
    );
    assert_eq!(c, 401);
    let (c, v) = api(dir, "GET", "/api/v1/workspaces/ghost/ssh-key", None);
    assert_eq!(c, 404);
    assert!(
        v["detail"].as_str().unwrap().contains("no such workspace"),
        "{v}"
    );
}

/// A raw create with the stub boot files; `extra` is more JSON members.
fn create_raw(dir: &Path, name: &str, extra: &str) -> (u16, serde_json::Value) {
    let (k, r) = base_files(dir);
    api(
        dir,
        "POST",
        "/api/v1/workspaces",
        Some(&format!(
            r#"{{"name":"{name}","kernel":"{k}","rootfs":"{r}"{extra}}}"#
        )),
    )
}

#[test]
fn parity_api_create_with_client_supplied_pubkey() {
    let d = start();
    let dir = d.dir.path();
    let (c, row) = create_raw(dir, "ws-cm", &format!(r#","ssh_pubkey":"{PUBKEY}""#));
    assert_eq!(c, 201, "{row}");
    let k = row["ssh_pubkey"].as_str().unwrap();
    assert!(
        k.starts_with("ssh-ed25519 ") && k.ends_with("msks-client:ws-cm"),
        "{k}"
    );
    assert!(!k.contains("operator@laptop"));
    let id = row["id"].as_str().unwrap();
    let (c, key) = api(
        dir,
        "GET",
        &format!("/api/v1/workspaces/{id}/ssh-key"),
        None,
    );
    assert_eq!(c, 200);
    assert!(key.get("type").is_none());
    assert_eq!(key["public_key"], row["ssh_pubkey"]);
}

#[test]
fn parity_api_create_accepts_any_pubkey_type_and_rejects_malformed() {
    let d = start();
    let dir = d.dir.path();
    // Another ECDSA curve (made with ssh-keygen) and a hardware-key label.
    let kf = dir.join("p384");
    assert!(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ecdsa", "-b", "384", "-N", "", "-f"])
            .arg(&kf)
            .status()
            .unwrap()
            .success()
    );
    let p384 = std::fs::read_to_string(dir.join("p384.pub")).unwrap();
    let p384: Vec<&str> = p384.split_whitespace().take(2).collect();
    let p384 = p384.join(" ");
    let sk = "sk-ssh-ed25519@openssh.com";
    let mut blob = (sk.len() as u32).to_be_bytes().to_vec();
    blob.extend_from_slice(sk.as_bytes());
    blob.extend_from_slice(b"rest");
    let sk_line = format!("{sk} {}", b64(&blob));
    for (i, line) in [p384, sk_line].iter().enumerate() {
        let name = format!("ws-any-{i}");
        let (c, row) = create_raw(
            dir,
            &name,
            &format!(r#","ssh_pubkey":"{line} operator@laptop""#),
        );
        assert_eq!(c, 201, "{row}");
        let k = row["ssh_pubkey"].as_str().unwrap();
        assert!(
            k.starts_with(&format!("{} ", line.split(' ').next().unwrap())),
            "{k}"
        );
        assert!(k.ends_with(&format!("msks-client:{name}")), "{k}");
        let id = row["id"].as_str().unwrap();
        let (c, key) = api(
            dir,
            "GET",
            &format!("/api/v1/workspaces/{id}/ssh-key"),
            None,
        );
        assert_eq!(c, 200);
        assert!(key.get("private_key").is_none());
    }
    // A malformed line: 400 before any row exists.
    let (c, v) = create_raw(dir, "ws-bad", r#","ssh_pubkey":"nonsense""#);
    assert_eq!(c, 400, "{v}");
    assert!(
        v["detail"].as_str().unwrap().contains("public key line"),
        "{v}"
    );
    let (c, _) = api(dir, "GET", "/api/v1/workspaces/ws-bad", None);
    assert_eq!(c, 404);
}

fn b64(b: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::new();
    for ch in b.chunks(3) {
        let n = (ch[0] as u32) << 16
            | (*ch.get(1).unwrap_or(&0) as u32) << 8
            | *ch.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= ch.len() {
                o.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                o.push('=');
            }
        }
    }
    o
}

#[test]
fn parity_api_create_records_egress_user_and_user_data() {
    let d = start();
    let dir = d.dir.path();
    // never-started delete
    let (c, v) = create_raw(dir, "never-started", "");
    assert_eq!(c, 201, "{v}");
    let (c, _) = api(
        dir,
        "DELETE",
        &format!("/api/v1/workspaces/{}", v["id"].as_str().unwrap()),
        None,
    );
    assert_eq!(c, 200);
    // egress: explicit true, default true, explicit false
    let (_, a) = create_raw(dir, "ws-eg", r#","egress":true"#);
    assert_eq!(a["egress"], true);
    let (_, f) = api(dir, "GET", "/api/v1/workspaces/ws-eg", None);
    assert_eq!(f["egress"], true);
    let (_, p) = create_raw(dir, "ws-plain", "");
    assert_eq!(p["egress"], true);
    let (_, q) = create_raw(dir, "ws-quiet", r#","egress":false"#);
    assert_eq!(q["egress"], false);
    // user_data rides into the row verbatim
    let payload = "#!/bin/sh\\necho seeded > /root/stamp\\n";
    let (c, ud) = create_raw(dir, "ws-ud", &format!(r#","user_data":"{payload}""#));
    assert_eq!(c, 201, "{ud}");
    assert_eq!(ud["user_data"], "#!/bin/sh\necho seeded > /root/stamp\n");
    let (_, f) = api(dir, "GET", "/api/v1/workspaces/ws-ud", None);
    assert_eq!(f["user_data"], ud["user_data"]);
    // the login user rides into the row and the key answer
    let bare = PUBKEY.split(' ').take(2).collect::<Vec<_>>().join(" ");
    let (c, u) = create_raw(
        dir,
        "ws-u",
        &format!(r#","user":"alice","ssh_pubkey":"{bare}""#),
    );
    assert_eq!(c, 201, "{u}");
    assert_eq!(u["login_user"], "alice");
    let (_, key) = api(
        dir,
        "GET",
        &format!("/api/v1/workspaces/{}/ssh-key", u["id"].as_str().unwrap()),
        None,
    );
    assert_eq!(key["user"], "alice");
    // a login name off the charset is a 422
    for bad in [
        "Alice",
        "alice'; rm -rf /; '",
        "alice\\nprintf \\\"pwned\\\"",
        "alice ",
        &"x".repeat(33),
    ] {
        let (c, _) = create_raw(dir, "ws-bad", &format!(r#","user":"{bad}""#));
        assert_eq!(c, 422, "{bad}");
    }
    // empty and oversized user_data
    let (c, v) = create_raw(dir, "ws-ud2", r#","user_data":"  \n""#);
    assert_eq!(c, 400, "{v}");
    assert!(
        v["detail"].as_str().unwrap().contains("user_data is empty"),
        "{v}"
    );
    let (c, _) = create_raw(
        dir,
        "ws-ud3",
        &format!(r#","user_data":"{}""#, "x".repeat(65537)),
    );
    assert_eq!(c, 422);
}

/// Start a workspace, then poll its row until `warnings` shows (or `secs` pass).
fn warnings_after_start(d: &Daemon, name: &str, secs: u64) -> (String, Option<serde_json::Value>) {
    let id = plain_workspace(d.dir.path(), name, false);
    let (c, _) = api(
        d.dir.path(),
        "POST",
        &format!("/api/v1/workspaces/{id}/start"),
        None,
    );
    assert_eq!(c, 200);
    let t = Instant::now();
    loop {
        let (_, v) = api(
            d.dir.path(),
            "GET",
            &format!("/api/v1/workspaces/{id}"),
            None,
        );
        if v.get("warnings").is_some() || t.elapsed() > Duration::from_secs(secs) {
            return (id, v.get("warnings").cloned());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn balloon_warns_when_the_guest_never_binds_the_driver() {
    let d = start_env(&[
        ("MSKSD_BALLOON_GRACE_S", "1".into()),
        ("FAKE_CH_BALLOON", "nodriver".into()),
    ]);
    let (id, w) = warnings_after_start(&d, "nb1", 10);
    let w = w.expect("a warning after the grace period");
    assert!(w[0].as_str().unwrap().contains("virtio_balloon"), "{w}");
    let url = format!("unix://{}", d.dir.path().join("s.sock").display());
    let (ok, out, err) = msks_text(&url, None, None, &["ls"]);
    assert!(
        ok && err.contains("warning: nb1:") && err.contains("virtio_balloon"),
        "{err}"
    );
    assert!(!out.contains("virtio_balloon"), "{out}");
    let (ok, _, err) = msks_text(&url, None, None, &["info", &id]);
    assert!(ok && err.contains("warning: nb1:"), "{err}");
    // JSON keeps the field and prints no warning line.
    let (ok, out, err) = msks_text(&url, None, None, &["--json", "info", &id]);
    assert!(
        ok && out.contains("\"warnings\"") && !err.contains("warning:"),
        "{out}{err}"
    );
    // Stopping the workspace clears it.
    let (c, _) = api(
        d.dir.path(),
        "POST",
        &format!("/api/v1/workspaces/{id}/stop"),
        None,
    );
    assert_eq!(c, 200);
    let (_, v) = api(
        d.dir.path(),
        "GET",
        &format!("/api/v1/workspaces/{id}"),
        None,
    );
    assert!(v.get("warnings").is_none(), "{v}");
}

#[test]
fn balloon_does_not_warn_while_the_guest_is_still_booting() {
    // The driver binds on the 3rd probe, inside the 3 s grace period.
    let d = start_env(&[
        ("MSKSD_BALLOON_GRACE_S", "3".into()),
        ("FAKE_CH_BALLOON", "late:2".into()),
    ]);
    let (_, w) = warnings_after_start(&d, "nb2", 6);
    assert!(w.is_none(), "{w:?}");
}

#[test]
fn balloon_does_not_warn_when_the_driver_is_bound_or_the_balloon_is_off() {
    let d = start_env(&[("MSKSD_BALLOON_GRACE_S", "1".into())]);
    let (_, w) = warnings_after_start(&d, "nb3", 3);
    assert!(w.is_none(), "{w:?}");
    drop(d);
    let d = start_env(&[
        ("MSKSD_BALLOON", "false".into()),
        ("MSKSD_BALLOON_GRACE_S", "1".into()),
        ("FAKE_CH_BALLOON", "nodriver".into()),
    ]);
    let (_, w) = warnings_after_start(&d, "nb4", 3);
    assert!(w.is_none(), "{w:?}");
}

#[test]
fn answers_are_tables_by_default_and_json_with_the_flag() {
    let d = start();
    let url = format!("unix://{}", d.dir.path().join("s.sock").display());
    let (ok, out, _) = msks_text(&url, None, None, &["health"]);
    assert!(
        ok && !out.contains('{')
            && out
                .lines()
                .any(|l| l.starts_with("status") && l.ends_with("ok")),
        "{out}"
    );
    let (ok, out, _) = msks_text(&url, None, None, &["--json", "health"]);
    assert!(ok && out.contains("\"status\": \"ok\""), "{out}");
    let (ok, out, _) = msks_text(&url, None, None, &["tokens", "ls"]);
    assert!(ok, "{out}");
    assert!(
        !out.contains('['),
        "an empty list prints nothing, not []: {out:?}"
    );
    let (ok, out, _) = msks_text(&url, None, None, &["tokens", "create", "t1"]);
    assert!(
        ok && out
            .lines()
            .any(|l| l.starts_with("name") && l.ends_with("t1")),
        "{out}"
    );
    let (ok, out, _) = msks_text(&url, None, None, &["tokens", "ls"]);
    assert!(
        ok && out.lines().next().unwrap().starts_with("NAME") && out.contains("t1"),
        "{out}"
    );
}

// ---- sbx-style policy: stored rules, check, log, persistence across restarts.
#[test]
fn policy_rules_check_and_persist() {
    let d = start();
    let ca = d.dir.path().join("msks-ca.pem");
    let url = format!("https://127.0.0.1:{}", d.port);
    let run = |args: &[&str]| msks(&url, Some("boot-token"), Some(&ca), args);

    // Nothing stored: everything passes.
    let (ok, out, err) = run(&["policy", "check", "api.example"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["verdict"], "allow");

    // A deny rule wins; a method-scoped one leaves other methods alone.
    let (ok, _, err) = run(&["policy", "deny", "evil.example"]);
    assert!(ok, "{err}");
    let (ok, out, err) = run(&["policy", "allow", "GET api.example/v1/*"]);
    assert!(ok, "{err}");
    let id = serde_json::from_str::<serde_json::Value>(&out).unwrap()["id"]
        .as_u64()
        .unwrap();
    let verdict = |args: &[&str]| {
        let (ok, out, err) = run(args);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        (
            v["verdict"].as_str().unwrap().to_string(),
            v["rule"].as_str().unwrap().to_string(),
        )
    };
    let (v, r) = verdict(&["policy", "check", "evil.example"]);
    assert_eq!(
        (v.as_str(), r.as_str()),
        ("deny", "http-deny: evil.example")
    );
    assert_eq!(
        verdict(&["policy", "check", "api.example", "-p", "/v1/x"]).0,
        "allow"
    );
    let (v, r) = verdict(&[
        "policy",
        "check",
        "api.example",
        "-m",
        "POST",
        "-p",
        "/v1/x",
    ]);
    assert_eq!(
        (v.as_str(), r.as_str()),
        ("deny", "http-allow: no rule matches")
    );
    assert_eq!(verdict(&["policy", "check", "other.example"]).0, "allow");

    // Bad input is a 422, an unknown workspace a 404.
    let (ok, _, err) = run(&["policy", "allow", ""]);
    assert!(!ok && err.contains("422"), "{err}");
    let (ok, _, err) = run(&["policy", "deny", "x.example", "-w", "nope"]);
    assert!(!ok && err.contains("404"), "{err}");

    // Listing, removing, and an empty log.
    let (_, out, _) = run(&["policy", "ls"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["rules"].as_array().unwrap().len(), 2);
    let (ok, _, err) = run(&["policy", "rm", &id.to_string()]);
    assert!(ok, "{err}");
    let (ok, _, err) = run(&["policy", "rm", &id.to_string()]);
    assert!(!ok && err.contains("404"), "{err}");
    assert_eq!(
        verdict(&["policy", "check", "api.example", "-m", "POST"]).0,
        "allow"
    );
    let (ok, out, err) = run(&["policy", "log"]);
    assert!(ok, "{err}");
    assert!(serde_json::from_str::<serde_json::Value>(&out).unwrap()["decisions"].is_array());

    // The file is what survives a restart.
    let stored = std::fs::read_to_string(d.dir.path().join("policy.json")).unwrap();
    assert!(
        stored.contains("evil.example") && !stored.contains("api.example"),
        "{stored}"
    );
    let (ok, _, err) = run(&["policy", "reset"]);
    assert!(ok, "{err}");
    assert_eq!(verdict(&["policy", "check", "evil.example"]).0, "allow");
}

// ---- sbx-shaped verbs: prune, df, exec/cp refusals.
#[test]
fn sbx_verbs_prune_df_and_argument_checks() {
    let d = start();
    let dir = d.dir.path();
    let ca = dir.join("msks-ca.pem");
    let url = format!("https://127.0.0.1:{}", d.port);
    let run = |args: &[&str]| msks(&url, Some("boot-token"), Some(&ca), args);
    plain_workspace(dir, "old-a", false);
    plain_workspace(dir, "old-b", false);
    // sbx-style names for existing verbs
    for args in [
        &["list"][..],
        &["inspect", "old-a"],
        &["port", "ls"],
        &["template", "ls"],
    ] {
        let (ok, _, err) = run(args);
        assert!(ok, "{args:?}: {err}");
    }

    let (ok, out, err) = run(&["prune", "--dry-run"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let mut names: Vec<_> = v["would_remove"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names, ["old-a", "old-b"]);
    // Without --force and without a terminal, it refuses.
    let (ok, _, err) = run(&["prune"]);
    assert!(!ok && err.contains("--force"), "{err}");
    let (ok, _, err) = run(&["df"]);
    assert!(ok, "{err}");
    let (ok, out, err) = run(&["prune", "--force"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["removed"].as_array().unwrap().len(), 2);
    let (_, out, _) = run(&["ls"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Nothing left: a clean no-op.
    let (ok, out, _) = run(&["prune", "--force"]);
    assert!(ok && out.contains("would_remove"), "{out}");
    // cp needs exactly one sandbox side; run knows its agents.
    let (ok, _, err) = run(&["cp", "a", "b"]);
    assert!(!ok && err.contains("sandbox:/path"), "{err}");
    let (ok, _, err) = run(&["run", "nosuchagent"]);
    assert!(!ok && err.contains("unknown agent"), "{err}");
}

#[test]
fn run_mints_one_sentinel_per_workspace_and_reuses_it() {
    let d = start();
    let dir = d.dir.path();
    let proj = dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let (k, r) = base_files(dir);
    let body =
        format!(r#"{{"name":"shell-proj","kernel":"{k}","rootfs":"{r}","ssh_pubkey":"{PUBKEY}"}}"#);
    let (c, v) = api(dir, "POST", "/api/v1/workspaces", Some(&body));
    assert_eq!(c, 201, "{v}");
    let wid = v["id"].as_str().unwrap().to_string();
    let cfg = dir.join("cfg");
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(["--json", "run", "shell", "--detach"])
            .arg(&proj)
            .env("MSKSC_URL", format!("https://127.0.0.1:{}", d.port))
            .env("MSKSC_TOKEN", "boot-token")
            .env("MSKSC_CAFILE", dir.join("msks-ca.pem"))
            .env("XDG_CONFIG_HOME", &cfg)
            .env("ANTHROPIC_API_KEY", "sk-ant-real")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GH_TOKEN")
            .env_remove("GEMINI_API_KEY")
            .output()
            .unwrap()
    };
    let o = run();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{err}");
    assert!(!err.contains("warning"), "{err}");
    let cache: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cfg.join("msks/sentinels.json")).unwrap())
            .unwrap();
    let sentinel = cache[format!("{wid}/anthropic")]
        .as_str()
        .unwrap()
        .to_string();
    assert!(sentinel.starts_with("mskssec1_"), "{sentinel}");
    assert!(
        !std::fs::read_to_string(cfg.join("msks/sentinels.json"))
            .unwrap()
            .contains("sk-ant-real")
    );
    // Second run: the cache answers; no second mint, so no "already has" warning.
    let o = run();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success() && !err.contains("warning"), "{err}");
    let (c, rows) = api(dir, "GET", "/api/v1/secrets", None);
    assert_eq!(c, 200);
    let n = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["name"] == "anthropic")
        .count();
    assert_eq!(n, 1, "{rows}");
}

#[test]
fn suspend_and_resume_through_snapshot() {
    let d = start();
    let dir = d.dir.path();
    let (k, r) = base_files(dir);
    let body = format!(
        r#"{{"name":"snap","kernel":"{k}","rootfs":"{r}","ssh_pubkey":"{PUBKEY}"}}"#
    );
    let (c, v) = api(dir, "POST", "/api/v1/workspaces", Some(&body));
    assert_eq!(c, 201, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let url = |tail: &str| format!("/api/v1/workspaces/{id}/{tail}");
    // Suspending a stopped workspace is a conflict.
    let (c, _) = api(dir, "POST", &url("suspend"), None);
    assert_eq!(c, 409);
    let (c, v) = api(dir, "POST", &url("start"), None);
    assert_eq!(c, 200, "{v}");
    assert_eq!(v["resumed"], false);
    let (c, v) = api(dir, "POST", &url("suspend"), None);
    assert_eq!(c, 200, "{v}");
    assert_eq!(v["suspended"], true);
    let snap = dir.join("vms").join(&id).join("snapshot");
    assert!(snap.join("state.json").is_file(), "{snap:?}");
    // Nothing changed: the next start resumes and spends the snapshot.
    let (c, v) = api(dir, "POST", &url("start"), None);
    assert_eq!(c, 200, "{v}");
    assert_eq!(v["resumed"], true, "{v}");
    assert!(!snap.exists());
    // The guest clock lags after a resume: flagged until a client fixes it.
    let (_, k) = api(dir, "GET", &url("clock-synced"), None);
    assert_eq!(k["stale"], true, "{k}");
    api(dir, "POST", &url("clock-synced"), None);
    let (_, k) = api(dir, "GET", &url("clock-synced"), None);
    assert_eq!(k["stale"], false, "{k}");
    // --cold drops a snapshot; a changed disk invalidates one.
    api(dir, "POST", &url("suspend"), None);
    let (_, v) = api(dir, "POST", &url("start?cold=1"), None);
    assert_eq!(v["resumed"], false);
    assert!(!snap.exists());
    api(dir, "POST", &url("suspend"), None);
    let overlay = dir.join("vms").join(&id).join("root.qcow2");
    let f = std::fs::OpenOptions::new()
        .append(true)
        .open(&overlay)
        .unwrap();
    f.set_len(f.metadata().unwrap().len() + 4096).unwrap();
    drop(f);
    let (_, v) = api(dir, "POST", &url("start"), None);
    assert_eq!(v["resumed"], false, "a changed disk must not resume: {v}");
    // `stop?suspend=1` is a suspend; a plain stop leaves nothing to resume.
    let (_, v) = api(dir, "POST", &url("stop?suspend=1"), None);
    assert_eq!(v["suspended"], true, "{v}");
    let (_, v) = api(dir, "POST", &url("start"), None);
    assert_eq!(v["resumed"], true, "{v}");
    let (_, v) = api(dir, "POST", &url("stop"), None);
    assert!(v.get("suspended").is_none(), "{v}");
    assert!(!snap.exists());
    kill_vmms_of(dir);
}

#[test]
fn image_import_streams_a_local_file_with_name_and_version() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);
    let img = make_image(dir, "streamed", "1.0");
    let (ok, out, err) = run(&[
        "image",
        "import",
        img.to_str().unwrap(),
        "--name",
        "renamed",
        "--version",
        "2.5",
    ]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["name"], "renamed", "{out}");
    assert_eq!(v["version"], "2.5", "{out}");
    // The upload leaves no scratch copy behind.
    let inc = dir.join("images/incoming");
    assert!(
        !inc.exists() || std::fs::read_dir(&inc).unwrap().next().is_none(),
        "{inc:?}"
    );
    // A file that is not an image is a 400 about the archive, not about a path.
    let junk = dir.join("junk.tar");
    std::fs::write(&junk, b"not an archive").unwrap();
    let (ok, _, err) = run(&["image", "import", junk.to_str().unwrap()]);
    assert!(!ok && err.contains("400"), "{err}");
}

#[test]
fn template_save_turns_a_stopped_workspace_into_an_image() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);
    let img = make_image(dir, "tpl", "1.0");
    let (ok, _, err) = run(&["image", "import", img.to_str().unwrap()]);
    assert!(ok, "{err}");
    let (ok, _, err) = run(&["create", "src", "--image", "tpl"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run(&["start", "src"]);
    assert!(ok, "{err}");
    // A running workspace cannot be saved.
    let (ok, _, err) = run(&["template", "save", "src", "mine"]);
    assert!(!ok && err.contains("409"), "{err}");
    let (ok, _, err) = run(&["stop", "src"]);
    assert!(ok, "{err}");
    let (ok, out, err) = run(&["template", "save", "src", "mine", "--version", "2"]);
    assert!(ok, "{err}");
    assert!(out.contains("mine:2"), "{out}");
    let (_, out, _) = run(&["template", "ls"]);
    assert!(out.contains("mine"), "{out}");
    // Same name again: taken by another hash only if the disk differs; a new workspace boots from it.
    let (ok, _, err) = run(&["create", "copy", "--image", "mine"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run(&["start", "copy"]);
    assert!(ok, "{err}");
    let _ = run(&["stop", "copy"]);
}

#[test]
fn port_publish_and_unpublish_use_the_sbx_syntax() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);
    plain_workspace(dir, "pub-a", true);
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let spec = format!("127.0.0.1:{port}:8080");
    let (ok, _, err) = run(&["port", "publish", "pub-a", &spec]);
    assert!(ok, "{err}");
    let (_, out, _) = run(&["port", "ls", "pub-a"]);
    assert!(out.contains("8080") && out.contains(&port.to_string()), "{out}");
    let (ok, _, err) = run(&["port", "unpublish", "pub-a", &spec]);
    assert!(ok, "{err}");
    let (_, out, _) = run(&["port", "ls", "pub-a"]);
    assert!(!out.contains(&port.to_string()), "{out}");
    let (ok, _, err) = run(&["port", "unpublish", "pub-a", &spec]);
    assert!(!ok && err.contains("no published port"), "{err}");
    let (ok, _, err) = run(&["port", "publish", "pub-a", "53/udp"]);
    assert!(!ok && err.contains("tcp"), "{err}");
}

#[test]
fn prune_all_stops_and_removes_running_workspaces() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);
    let img = make_image(dir, "pr", "1.0");
    assert!(run(&["image", "import", img.to_str().unwrap()]).0);
    assert!(run(&["create", "up", "--image", "pr"]).0);
    assert!(run(&["start", "up"]).0);
    let (ok, out, err) = run(&["prune", "--all", "--force"]);
    assert!(ok, "{err}");
    assert!(out.contains("up"), "{out}");
    let (_, out, _) = run(&["ls"]);
    assert!(!out.contains("\"up\""), "{out}");
}

#[test]
fn parity_template_prune_ls_quiet_and_format_yaml() {
    let d = start();
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);
    let used = make_image(dir, "used", "1.0");
    let spare = make_image(dir, "spare", "1.0");
    assert!(run(&["template", "load", used.to_str().unwrap()]).0);
    assert!(run(&["template", "load", spare.to_str().unwrap()]).0);
    assert!(run(&["create", "box", "--image", "used"]).0);
    // Dry run removes nothing; the real prune drops only the unused image.
    let (ok, out, err) = run(&["template", "prune", "--dry-run"]);
    assert!(ok && out.contains("spare:1.0") && !out.contains("used:1.0"), "{out} {err}");
    assert!(run(&["template", "inspect", "spare:1.0"]).0);
    let (ok, out, err) = run(&["template", "prune"]);
    assert!(ok && out.contains("spare:1.0"), "{out} {err}");
    let (_, out, _) = run(&["template", "ls"]);
    assert!(out.contains("used") && !out.contains("spare"), "{out}");
    // ls -q: names only; --format yaml: YAML instead of JSON.
    let (ok, out, err) = run(&["ls", "-q"]);
    assert!(ok && out.trim() == "box", "{out} {err}");
    let (ok, out, err) = run(&["--format", "yaml", "ls"]);
    assert!(ok && out.contains("name: box") && !out.contains('{'), "{out} {err}");
    // policy approval ls maps to the egress trail: an empty list for a workspace with nothing held.
    let (ok, _, err) = run(&["policy", "approval", "ls", "box"]);
    assert!(ok, "{err}");
}

#[test]
fn parity_host_tool_call_over_the_workspace_socket() {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("shares");
    std::fs::create_dir_all(root.join("data")).unwrap();
    let fake = tmp.path().join("virtiofsd");
    std::fs::write(&fake, "#!/bin/sh\n[ \"$1\" = --version ] && { echo 'virtiofsd 1.13.0'; exit 0; }\nsleep 60\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let d = start_env(&[
        ("MSKSD_MOUNT_HOST_ROOTS", format!("[\"{}\"]", root.display())),
        ("MSKSD_VIRTIOFSD", fake.display().to_string()),
    ]);
    let dir = d.dir.path();
    let url = format!("unix://{}", dir.join("s.sock").display());
    let run = |a: &[&str]| msks(&url, None, None, a);
    let (k, r) = base_files(dir);
    let share = format!("{}:/mnt/data", root.join("data").display());
    let (ok, out, err) = run(&["create", "ht", "--kernel", &k, "--rootfs", &r, "--share", &share]);
    assert!(ok, "{err}");
    let id = serde_json::from_str::<serde_json::Value>(&out).unwrap()["id"].as_str().unwrap().to_string();
    let (ok, _, err) = run(&["start", "ht"]);
    assert!(ok, "{err}");
    let sock = dir.join("vms").join(&id).join("vsock.sock_1025");
    let call = |argv: &[&str], cwd: &str| -> (String, i32) {
        let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        let ex = msks_agent_proto::Exec {
            argv: argv.iter().map(|x| x.to_string()).collect(),
            cwd: Some(cwd.into()),
            ..Default::default()
        };
        s.write_all(&msks_agent_proto::Frame::json(msks_agent_proto::Kind::Exec, &ex).encode()).unwrap();
        s.write_all(&msks_agent_proto::Frame::new(msks_agent_proto::Kind::Eof, Vec::new()).encode()).unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        let (mut out, mut code) = (String::new(), -1);
        while let Ok(Some(f)) = msks_agent_proto::Frame::decode(&mut buf) {
            match f.kind {
                msks_agent_proto::Kind::Stdout | msks_agent_proto::Kind::Error => out += &String::from_utf8_lossy(&f.payload),
                msks_agent_proto::Kind::Exit => code = f.parse::<msks_agent_proto::Exit>().unwrap().code,
                _ => {}
            }
        }
        (out, code)
    };
    // Default deny.
    let (out, code) = call(&["echo", "hi"], "/mnt/data");
    assert_eq!(code, 126, "{out}");
    assert!(out.contains("not allowed"), "{out}");
    // Allowed by rule: runs on the host.
    let (ok, _, err) = run(&["host-tool", "allow", "echo", "--any-args"]);
    assert!(ok, "{err}");
    let (out, code) = call(&["echo", "from", "host"], "/mnt/data");
    assert_eq!((out.as_str(), code), ("from host\n", 0));
    // A directory the workspace does not share is refused.
    let (_, code) = call(&["echo", "x"], "/etc");
    assert_eq!(code, 126);
    // The audit and rule listing.
    let (ok, out, err) = run(&["host-tool", "log"]);
    assert!(ok && out.contains("echo") && out.contains("deny") && out.contains("allow"), "{out} {err}");
    let (ok, out, _) = run(&["host-tool", "ls"]);
    assert!(ok && out.contains("echo"), "{out}");
    let (ok, _, _) = run(&["host-tool", "rm", "1"]);
    assert!(ok);
    let (_, code) = call(&["echo", "again"], "/mnt/data");
    assert_eq!(code, 126);
    let _ = run(&["stop", "ht"]);
}

/// TTL and schedules: the daemon's loop (50 ms ticks here) stops a workspace
/// whose TTL ran out and runs scheduled commands through the guest agent.
#[test]
fn history_and_usage_endpoints() {
    let d = start_env(&[("MSKSD_STATS_TICK_MS", "100".into())]);
    let dir = d.dir.path();
    let id = plain_workspace(dir, "charted", true);
    // stopped: no guest to read, and no samples
    let (st, v) = api(dir, "GET", &format!("/api/v1/workspaces/{id}/usage/procs"), None);
    assert_eq!(st, 409, "{v}");
    let (st, v) = api(dir, "POST", &format!("/api/v1/workspaces/{id}/start"), None);
    assert!(st < 300, "{v}");
    let mut n = 0;
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (_, v) = api(dir, "GET", &format!("/api/v1/stats/history?id={id}"), None);
        n = v["workspaces"][&id].as_array().map_or(0, |a| a.len());
        if n >= 3 {
            let s = &v["workspaces"][&id][0];
            assert!(s[1].as_f64().unwrap() > 0.0, "rss: {v}");
            assert!(v["host"]["mem_total"].as_u64().unwrap() > 0, "{v}");
            assert!(v["host"]["samples"].as_array().unwrap().len() >= 3, "{v}");
            break;
        }
    }
    assert!(n >= 3, "only {n} samples");
    // the host-side disk breakdown is there whether or not the guest answers
    let (st, v) = api(dir, "GET", &format!("/api/v1/workspaces/{id}/usage/disk"), None);
    assert_eq!(st, 200, "{v}");
    assert!(v["host"]["root"]["max_bytes"].as_u64().unwrap() > 0, "{v}");
    assert!(v["host"]["image"]["shared"].as_bool().unwrap(), "{v}");
    assert!(v["guest"].is_object() || v["guest_error"].is_string(), "{v}");
    // a name filter that matches nothing leaves the workspaces out
    let (_, v) = api(dir, "GET", "/api/v1/stats/history?id=nope", None);
    assert!(v["workspaces"].as_object().unwrap().is_empty(), "{v}");
}

#[test]
fn ttl_and_schedule_run_in_the_daemon_loop() {
    let d = start_env(&[("MSKSD_LIFECYCLE_TICK_MS", "100".into())]);
    let dir = d.dir.path();
    let me = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();
    let id = plain_workspace(dir, "timed", true);
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(args)
            .env("MSKSC_URL", format!("unix://{}", dir.join("s.sock").display()))
            .env("MSKSC_PUBKEY_FILE", test_pubkey())
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (code, _, err) = run(&["start", "timed"]);
    assert_eq!(code, 0, "{err}");
    // Bad inputs are refused before anything is stored.
    let (code, _, err) = run(&["schedule", "add", "timed", "--every", "10s", "--", "true"]);
    assert_ne!(code, 0);
    assert!(err.contains("out of range"), "{err}");
    let (code, _, _) = run(&["ttl", "set", "timed", "soon"]);
    assert_ne!(code, 0);
    // Run-now: the command's output and exit status come back and are kept.
    let mark = dir.join("ran.txt");
    let line = format!("echo tick >> {}; echo out-$HOME", mark.display());
    let _ = &me;
    let (code, out, err) = run(&["schedule", "add", "timed", "--every", "1h", "-u", &me, "--", &line]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Scheduled #1") && out.contains("every 1h"), "{out}");
    let (code, out, err) = run(&["schedule", "run", "timed", "1"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("out-") && out.contains("-- ok"), "{out}");
    assert_eq!(std::fs::read_to_string(&mark).unwrap(), "tick\n");
    let (_, out, _) = run(&["schedule", "ls"]);
    assert!(out.contains("timed") && out.contains("every 1h") && out.contains("ok"), "{out}");
    let (code, out, _) = run(&["--json", "schedule", "ls", "timed"]);
    assert_eq!(code, 0);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&out).unwrap()[0]["last_status"], "ok");
    // A schedule due now runs by itself (fast path through the API: 1 s).
    let body = format!(r#"{{"command":"echo auto >> {}","every_secs":1,"user":"{me}"}}"#, mark.display());
    let (c, v) = api(dir, "POST", &format!("/api/v1/workspaces/{id}/schedules"), Some(&body));
    assert_eq!(c, 200, "{v}");
    let t = Instant::now();
    while !std::fs::read_to_string(&mark).unwrap_or_default().contains("auto") {
        assert!(t.elapsed() < Duration::from_secs(10), "the timer never ran the command");
        std::thread::sleep(Duration::from_millis(100));
    }
    let (code, _, _) = run(&["schedule", "rm", "timed", "2"]);
    assert_eq!(code, 0);
    // TTL: stops the workspace once it is up.
    let (c, v) = api(dir, "PUT", &format!("/api/v1/workspaces/{id}/ttl"), Some(r#"{"seconds":1}"#));
    assert_eq!(c, 200, "{v}");
    let (_, out, _) = run(&["ttl", "ls"]);
    assert!(out.contains("timed") && out.contains("stop"), "{out}");
    let t = Instant::now();
    loop {
        let (_, v) = api(dir, "GET", &format!("/api/v1/workspaces/{id}"), None);
        if v["status"] == "stopped" {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "TTL never stopped it: {v}");
        std::thread::sleep(Duration::from_millis(200));
    }
    let (_, out, _) = run(&["ttl", "ls"]);
    assert!(out.contains("No workspace has a TTL"), "{out}");
    // Removing: TTL with action rm deletes the row.
    let (c, _) = api(dir, "PUT", &format!("/api/v1/workspaces/{id}/ttl"), Some(r#"{"seconds":1,"action":"rm"}"#));
    assert_eq!(c, 200);
    let t = Instant::now();
    loop {
        let (c, _) = api(dir, "GET", &format!("/api/v1/workspaces/{id}"), None);
        if c == 404 {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "TTL rm never removed it");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `msks kit`: add a kit, create from it; the kit's hosts, TTL and size land
/// on the workspace, and flags on the command line beat the kit.
#[test]
fn kit_applies_at_create() {
    let d = start_env(&[]);
    let dir = d.dir.path();
    let (k, r) = base_files(dir);
    let kits = dir.join("kits");
    std::fs::create_dir_all(&kits).unwrap();
    let file = dir.join("mini.yaml");
    std::fs::write(
        &file,
        "name: mini\ndescription: test kit\ncpus: 3\nmem_mib: 512\nallow: [example.org]\npresets: [github]\nttl: 2h\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_msks"))
            .args(args)
            .env("MSKSC_URL", format!("unix://{}", dir.join("s.sock").display()))
            .env("MSKSC_PUBKEY_FILE", test_pubkey())
            .env("MSKSC_KITS_DIR", &kits)
            .output()
            .unwrap();
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (code, out, err) = run(&["kit", "add", file.to_str().unwrap()]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("example.org") && out.contains("github.com"), "{out}");
    let (_, out, _) = run(&["kit", "ls"]);
    assert!(out.contains("mini") && out.contains("test kit"), "{out}");
    let (code, _, err) = run(&["create", "nokit", "--kit", "ghost", "--kernel", &k, "--rootfs", &r]);
    assert_ne!(code, 0);
    assert!(err.contains("no kit ghost"), "{err}");
    let (code, out, err) = run(&["--json", "create", "kitted", "--kit", "mini", "--cpus", "2", "--kernel", &k, "--rootfs", &r]);
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!((v["cpus"].as_i64(), v["mem_mib"].as_i64()), (Some(2), Some(512)), "{v}");
    let (_, e) = api(dir, "GET", "/api/v1/workspaces/kitted/egress", None);
    let list: Vec<&str> = e["allow_list"].as_array().unwrap().iter().filter_map(|x| x.as_str()).collect();
    assert!(list.contains(&"example.org") && list.contains(&"github.com"), "{e}");
    let (_, t) = api(dir, "GET", "/api/v1/workspaces/kitted/ttl", None);
    assert!(t["remaining_secs"].as_i64().unwrap() > 7000, "{t}");
    let (code, _, _) = run(&["kit", "rm", "mini"]);
    assert_eq!(code, 0);
}

use super::*;

fn sandbox() -> Sandbox {
    serde_json::from_str(SANDBOX).expect("the sandbox file is valid")
}

fn run<'a>(modules: &'a Path) -> Run<'a> {
    Run {
        modules,
        package: "@made-up/dep",
        driver: b"",
        driver_extension: "cjs",
    }
}

/// Every option that keeps package code in. A changed line here is a changed
/// sandbox.
#[test]
fn the_container_gets_exactly_these_arguments() {
    let modules = Path::new("/repo/node_modules");
    let arguments = arguments(
        &sandbox(),
        &run(modules),
        Path::new("/private/recorder.mjs"),
        Path::new("/private/driver.cjs"),
        "polint-record-1",
        "1000:1000",
    );
    let expected = [
        "run",
        "--name polint-record-1",
        "--rm",
        "--log-driver none",
        "--ipc none",
        "--read-only",
        "--cap-drop ALL",
        "--security-opt no-new-privileges",
        "--pids-limit 256",
        "--memory 4g",
        "--memory-swap 4g",
        "--ulimit nofile=4096:4096",
        "--ulimit core=0",
        "--env HOME=/tmp",
        "--env HTTP_PROXY=",
        "--env HTTPS_PROXY=",
        "--env FTP_PROXY=",
        "--env NO_PROXY=",
        "--env ALL_PROXY=",
        "--env http_proxy=",
        "--env https_proxy=",
        "--env ftp_proxy=",
        "--env no_proxy=",
        "--env all_proxy=",
        "--pull never",
        "--network none",
        "--cpus 2",
        "--user 1000:1000",
        "--tmpfs /tmp:rw,nosuid,nodev,noexec,size=64m",
        "--tmpfs /out:rw,nosuid,nodev,noexec,size=64m,mode=1777",
        "--workdir /work",
        "--entrypoint timeout",
        "--env BENCH_MODE=calls",
        "--env BENCH_OUT=/out/result.json",
        "--env BENCH_DRIVER_AS_PACKAGE=1",
        "--env BENCH_DRIVER=/work/driver.cjs",
        "--env BENCH_ROOT=/work/node_modules/@made-up/dep",
        "--mount type=bind,\"source=/repo/node_modules\",target=/work/node_modules,readonly",
        "--mount type=bind,\"source=/private/driver.cjs\",target=/work/driver.cjs,readonly",
        "--mount type=bind,\"source=/private/recorder.mjs\",target=/recorder.mjs,readonly",
        "node@sha256:dc26ae92c9fb15cf6b1d63e20f0944b2efe0f115b20e00be48fb23fceb061c54",
        "-s KILL 120 sh -c",
        "node --expose-internals --import /recorder.mjs -e 0 >&2 && cat /out/result.json",
    ];
    assert_eq!(arguments.join(" "), expected.join(" "));
}

#[test]
fn a_mount_source_cannot_add_options() {
    assert_eq!(
        read_only(Path::new("/a,readonly=false\"b"), "/work"),
        "type=bind,\"source=/a,readonly=false\"\"b\",target=/work,readonly"
    );
}

#[test]
fn only_an_endpoint_on_this_machine_is_used() {
    for local in [
        "unix:///var/run/docker.sock",
        "npipe:////./pipe/docker_engine",
    ] {
        assert!(is_local(local), "{local}");
    }
    for remote in [
        "",
        "tcp://127.0.0.1:2375",
        "ssh://user@host",
        "http://host",
        "npipe:////server/pipe/docker_engine",
        "unix://relative.sock",
    ] {
        assert!(!is_local(remote), "{remote}");
    }
}

#[cfg(unix)]
fn program(directory: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(directory).expect("create a directory");
    let path = directory.join("docker");
    std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write a program");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

#[cfg(unix)]
#[test]
fn a_docker_from_the_repository_or_a_package_is_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("repo");
    let path = |directories: &[&Path]| std::env::join_paths(directories).expect("a PATH");
    let outside = temp.path().join("bin");
    program(&outside);
    program(&root.join("tools"));
    let package = temp.path().join("other/node_modules/.bin");
    program(&package);
    let linked = temp.path().join("linked");
    std::fs::create_dir_all(&linked).expect("create a directory");
    std::os::unix::fs::symlink(root.join("tools/docker"), linked.join("docker")).expect("link");

    let empty = temp.path().join("empty");
    let found = find_client(&path(&[&empty, &outside]), &root).expect("a docker");
    assert_eq!(found, outside.canonicalize().unwrap().join("docker"));
    assert!(find_client(&path(&[&empty]), &root).is_err());
    for inside in [
        root.join("tools").as_path(),
        Path::new("tools"),
        &package,
        &linked,
    ] {
        let error = find_client(&path(&[inside, &outside]), &root).expect_err("refused");
        assert!(error.contains("belongs to the repository"), "{error}");
    }
}

#[cfg(unix)]
fn shell(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", script]);
    command
}

#[cfg(unix)]
#[test]
fn both_streams_are_read_under_one_limit() {
    let limit = Duration::from_secs(20);
    let output = drain(&mut shell("printf out; printf err >&2; exit 3"), 6, limit)
        .expect("within the limit");
    assert_eq!(
        (output.status.code(), &output.stdout[..], &output.stderr[..]),
        (Some(3), &b"out"[..], &b"err"[..])
    );
    for endless in [
        "while :; do echo xxxxxxxxxxxxxxxx; done",
        "while :; do echo xxxxxxxxxxxxxxxx >&2; done",
        "printf 1234; printf 5678 >&2",
    ] {
        let error = drain(&mut shell(endless), 7, limit).expect_err(endless);
        assert!(error.contains("more than 7 bytes"), "{error}");
    }
}

#[cfg(unix)]
#[test]
fn a_run_ends_at_its_limit_and_does_not_wait_for_an_open_stream() {
    let short = Duration::from_millis(300);
    let started = Instant::now();
    let error = drain(&mut shell("exec sleep 60"), 10, short).expect_err("too long");
    assert!(error.contains("longer than"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(30));
}

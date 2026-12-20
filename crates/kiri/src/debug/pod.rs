//! A pod of Kiri's cluster: an ephemeral container that only waits, added by
//! `kubectl debug`, and the session in it by `kubectl exec` (`kubectl debug`
//! attaches too late for a short command's output), both the `kubectl` in the
//! `kiri-k8s` node.

use std::io::{self, Write};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::K8S_NODE as NODE;

use super::{
    FAILED, INT, LOADING, Lock, Options, PRELUDE, banner, bounded, docker, exit_code, finish, forget_int, image_id, lock_path, locked, output, pending, random_name, record, recorded,
    run_bounded, sanitise, shell_env, spawn, supervise, text, told_to_end, toolbox, turn,
};

/// How often a pod is read while its debug container starts.
const LOOK: Duration = Duration::from_millis(500);

/// What a pod's debug container runs while the session is `kubectl exec`ed into
/// it, until `END`. Should kiri be killed, it leaves once nothing else has run
/// in it (its cgroup) for a minute, so never under a session.
const HOLDER: &str = r#"trap 'kill $! 2>/dev/null; exit 0' TERM
{ echo $$ >/tmp/kiri-debug.holder; } 2>/dev/null
idle=0
while [ "$idle" -lt 60 ]; do
  sleep 1 & wait $! || exit 1
  read -r own </proc/$$/cgroup
  idle=$((idle + 1))
  for p in /proc/[0-9]*; do
    [ "$p" != /proc/$$ ] && { read -r other <"$p/cgroup"; } 2>/dev/null && [ "$other" = "$own" ] && idle=0
  done
done
exit 0"#;

/// In the pod's debug container, after the session: TERM what `PRELUDE` became,
/// if it still runs, then `HOLDER`, whose end takes anything left with it.
/// Never PID 1, which is the target's. It prints what it found (`Left`).
const END: &str = r#"p=$(cat /tmp/kiri-debug.pid 2>/dev/null)
h=$(cat /tmp/kiri-debug.holder 2>/dev/null)
if [ -z "$p" ]; then
  if [ -w /tmp ]; then echo never; else echo unknown; fi
elif [ "$p" -gt 1 ] && [ -d "/proc/$p" ] && kill -TERM "$p"; then
  echo alive
  for i in 1 2 3 4 5; do [ -d "/proc/$p" ] || break; sleep 1; done
else
  echo over
fi
[ "$h" -gt 1 ] && kill -TERM "$h""#;

/// The container of `pod` to debug: the one named, else the only one.
fn pick_container(pod: &Value, wanted: Option<&str>) -> Result<String, String> {
    let name = pod["metadata"]["name"].as_str().unwrap_or_default();
    if pod["spec"]["hostPID"] == true {
        return Err(format!("pod {name} uses the node's PID namespace (hostPID): /proc/1/root there would be the node's root"));
    }
    if pod["spec"]["shareProcessNamespace"] == true {
        return Err(format!("pod {name} shares one PID namespace between its containers (shareProcessNamespace): /proc/1/root there would not be the container's"));
    }
    let list = |field: &str| pod["spec"][field].as_array().into_iter().flatten();
    let main: Vec<&str> = list("containers").filter_map(|c| c["name"].as_str()).collect();
    // An init container that keeps running (a sidecar) can be named.
    let sidecars = list("initContainers").filter(|c| c["restartPolicy"] == "Always").filter_map(|c| c["name"].as_str());
    let all: Vec<&str> = main.iter().copied().chain(sidecars).collect();
    let picked = match wanted {
        Some(w) if all.contains(&w) => w,
        Some(w) => return Err(format!("pod {name} has no container {w:?}; it has: {}", all.join(", "))),
        None => match main[..] {
            [only] => only,
            [] => return Err(format!("pod {name} has no containers")),
            _ => {
                let namespace = pod["metadata"]["namespace"].as_str().unwrap_or("default");
                return Err(format!("pod {name} has several containers ({}): name one, k8s://{namespace}/{name}/CONTAINER", main.join(", ")));
            }
        },
    };
    let running = ["containerStatuses", "initContainerStatuses"]
        .iter()
        .flat_map(|f| pod["status"][f].as_array().into_iter().flatten())
        .any(|s| s["name"] == picked && s["state"]["running"].is_object());
    if !running {
        return Err(format!("container {picked} of pod {name} is not running, so there are no processes to join"));
    }
    Ok(picked.to_owned())
}

/// `docker exec`'s arguments adding the ephemeral container `helper`, which
/// only waits (`HOLDER`): `kubectl debug` without attaching. `loaded` is for a
/// toolbox put in the node, which is never pulled, with what it is told of the
/// session.
fn kubectl_debug_args(namespace: &str, pod: &str, container: &str, id: &str, helper: &str, image: &str, loaded: Option<&[String]>) -> Vec<String> {
    let target = sanitise(&format!("{pod}/{container}"));
    let mut args: Vec<String> = [
        "exec",
        NODE,
        "timeout",
        "-s",
        "KILL",
        "12",
        "kubectl",
        "debug",
        // Its notes go to standard output, which is the command's.
        "--quiet",
        "--namespace",
        namespace,
        pod,
        &format!("--image={image}"),
        &format!("--target={container}"),
        &format!("--container={helper}"),
        "--profile=general",
        &format!("--env=KIRI_DEBUG_TARGET={target}"),
        &format!("--env=KIRI_DEBUG_ID={id}"),
        "--env=KIRI_DEBUG_ROOT=/proc/1/root",
    ]
    .map(str::to_owned)
    .to_vec();
    if let Some(shell) = loaded {
        args.extend(shell.iter().map(|env| format!("--env={env}")));
        args.push("--image-pull-policy=Never".to_owned());
    }
    args.push("--".to_owned());
    // Kubernetes expands `$(VAR)` in a pod's command and reads `$$` as `$`.
    args.extend(["/bin/sh", "-c", HOLDER, "kiri-debug-hold"].map(|a| a.replace('$', "$$")));
    args
}

/// The id of `container` in `pod`, without its runtime's name.
fn container_id(pod: &Value, container: &str) -> String {
    let id = ["containerStatuses", "initContainerStatuses"]
        .iter()
        .flat_map(|f| pod["status"][f].as_array().into_iter().flatten())
        .find(|s| s["name"] == container)
        .and_then(|s| s["containerID"].as_str());
    sanitise(id.unwrap_or_default().rsplit("//").next().unwrap_or_default())
}

/// The image of `container` in `pod`, as its spec names it.
fn image_of(pod: &Value, container: &str) -> String {
    let all = ["containers", "initContainers"].iter().flat_map(|f| pod["spec"][f].as_array().into_iter().flatten());
    all.into_iter().find(|c| c["name"] == container).map(|c| text(&c["image"])).unwrap_or_default()
}

/// The name the node has `toolbox` under, its own for each build of it.
fn node_name(toolbox: &str, id: &str) -> String {
    format!("{toolbox}-{}", id.trim_start_matches("sha256:").chars().take(12).collect::<String>())
}

/// Puts `toolbox` in the node's containerd, which doesn't see the engine's
/// images, and returns its name there.
fn load(toolbox: &str) -> io::Result<String> {
    let id = image_id(toolbox)?.ok_or_else(|| io::Error::other(format!("{toolbox} is gone")))?;
    let name = node_name(toolbox, &id);
    // One load at a time: they share the name, which is the engine's to save.
    let _turn = turn(LOADING, "load of the toolbox into Kiri's Kubernetes")?;
    record(&name);
    // A killed load's: only the name goes, the image keeps its own.
    let _ = run_bounded(&["rmi", &name]);
    let there = || output(&["exec", NODE, "ctr", "-n", "k8s.io", "images", "ls", "-q", &format!("name=={name}")]).map(|o| !o.trim_ascii().is_empty());
    if there()? {
        return Ok(name);
    }
    say!("kiri: loading the toolbox into Kiri's Kubernetes");
    output(&["tag", toolbox, &name])?;
    let copied = (|| {
        let mut save = docker(&["save", &name])?;
        save.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut save = spawn(&mut save)?;
        // The `Command` holds our end of the pipe until it is dropped, as it is
        // here: else a `save` whose reader died would wait for ever.
        let import = docker(&["exec", "-i", NODE, "ctr", "-n", "k8s.io", "images", "import", "-"]).and_then(|mut import| {
            import.stdin(save.stdout.take().expect("piped")).stdout(Stdio::null()).stderr(Stdio::piped());
            spawn(&mut import)
        });
        let imported = import.and_then(finish);
        if imported.is_err() {
            let _ = save.kill();
        }
        // The reader's failure first: the writer's is then only a broken pipe.
        let saved = finish(save);
        imported.and(saved)
    })();
    // Only the name: the image keeps its own.
    let _ = run_bounded(&["rmi", &name]);
    copied.map_err(|e| io::Error::other(format!("could not load the toolbox into Kiri's Kubernetes: {e}")))?;
    remove_older(&name);
    Ok(name)
}

/// The toolboxes Kiri loaded into the node's containerd, but for `current` and
/// those a container there is of. `containers` is `ctr containers ls`'s table.
fn older<'a>(images: &'a str, containers: &str, current: &str, ours: impl Fn(&str) -> bool) -> Vec<&'a str> {
    let used: Vec<&str> = containers.lines().filter_map(|l| l.split_whitespace().nth(1)).collect();
    let loaded = |image: &str| image.strip_prefix(toolbox::REPOSITORY).and_then(|i| i.strip_prefix(':')).and_then(toolbox::tag_kind) == Some(true);
    images.lines().map(str::trim).filter(|image| loaded(image) && ours(image) && *image != current && !used.contains(image)).collect()
}

/// Frees what earlier toolboxes take in the node: by `crictl`, as `ctr images
/// rm` would leave the image under its digest's name.
fn remove_older(current: &str) {
    let ctr = |args: &[&str]| bounded(&[&["exec", NODE, "ctr", "-n", "k8s.io"][..], args].concat()).map(|o| String::from_utf8_lossy(&o).into_owned());
    let (Ok(images), Ok(containers)) = (ctr(&["images", "ls", "-q"]), ctr(&["containers", "ls"])) else { return };
    for image in older(&images, &containers, current, recorded()) {
        let _ = run_bounded(&["exec", NODE, "crictl", "rmi", image]);
    }
}

/// `docker exec`'s arguments running the session in `helper` by `kubectl
/// exec`, which passes a command as it is.
fn kubectl_exec_args(namespace: &str, pod: &str, helper: &str, tty: bool, cmd: &[String]) -> Vec<String> {
    let it = if tty { "-it" } else { "-i" };
    let exec = ["exec", it, NODE, "kubectl", "exec", it, "--quiet", "--namespace", namespace, pod, "--container", helper, "--"];
    let prelude = ["/bin/sh", "-c", PRELUDE, "kiri-debug"];
    exec.into_iter().chain(prelude).map(str::to_owned).chain(cmd.iter().cloned()).collect()
}

#[derive(Debug, PartialEq, Eq)]
enum Ephemeral {
    /// The pod never got it: the API refused it.
    Absent,
    Waiting { reason: String, message: String },
    Running,
    Exited(i32),
}

fn ephemeral_state(pod: &Value, helper: &str) -> Ephemeral {
    let named = |v: &Value| v.as_array().into_iter().flatten().find(|c| c["name"] == helper).cloned();
    if named(&pod["spec"]["ephemeralContainers"]).is_none() {
        return Ephemeral::Absent;
    }
    let status = named(&pod["status"]["ephemeralContainerStatuses"]).unwrap_or_default();
    let state = &status["state"];
    if let Some(code) = state["terminated"]["exitCode"].as_i64() {
        return Ephemeral::Exited(i32::try_from(code).unwrap_or(FAILED));
    }
    if state["running"].is_object() {
        return Ephemeral::Running;
    }
    let waiting = &state["waiting"];
    Ephemeral::Waiting { reason: waiting["reason"].as_str().unwrap_or("not started").to_owned(), message: text(&waiting["message"]) }
}

/// A waiting reason the container doesn't leave by itself.
fn never_starts(reason: &str) -> bool {
    matches!(reason, "ErrImagePull" | "ErrImageNeverPull" | "ImagePullBackOff" | "InvalidImageName" | "CreateContainerConfigError" | "CreateContainerError" | "RunContainerError")
}

fn did_not_start(reason: &str, message: &str) -> io::Error {
    let colon = if message.is_empty() { "" } else { ": " };
    io::Error::other(format!("the debug container did not start: {reason}{colon}{message}"))
}

/// The pod, from the node's kubectl. For the `cleanup`, a signal doesn't end
/// the read.
fn get_pod(namespace: &str, pod: &str, cleanup: bool) -> io::Result<Value> {
    // The node ends a kubectl that gets no answer, as in ui/k8s.rs.
    let args = ["exec", NODE, "timeout", "-s", "KILL", "10", "kubectl", "get", "pod", "--namespace", namespace, pod, "-o", "json"];
    let out = if cleanup { bounded(&args) } else { output(&args) }?;
    serde_json::from_slice(&out).map_err(|e| io::Error::other(format!("unreadable pod {pod}: {e}")))
}

/// Whether the debug container `helper` is up (`Ok`), or never will be, from a
/// read of the pod. `None` to read again.
fn holder_up(pod: &Value, helper: &str) -> Option<io::Result<()>> {
    let over = matches!(pod["status"]["phase"].as_str(), Some("Succeeded" | "Failed")) || !pod["metadata"]["deletionTimestamp"].is_null();
    let why = match ephemeral_state(pod, helper) {
        Ephemeral::Running => return Some(Ok(())),
        Ephemeral::Exited(code) => io::Error::other(format!("the debug container ended at once (exit {code}): its image needs /bin/sh and sleep")),
        Ephemeral::Absent => io::Error::other("Kubernetes did not add the debug container"),
        Ephemeral::Waiting { reason, message } if never_starts(&reason) => did_not_start(&reason, &message),
        Ephemeral::Waiting { .. } if over => io::Error::other("the pod is ending: its debug container won't start"),
        Ephemeral::Waiting { .. } => return None,
    };
    Some(Err(why))
}

/// Waits for `helper` to run: as long as its image takes to pull, and no
/// longer once it can't. A signal ends the wait.
fn await_holder(namespace: &str, pod: &str, helper: &str) -> io::Result<()> {
    let mut failing = None;
    loop {
        if pending().is_some() {
            return Err(io::Error::other("interrupted"));
        }
        match get_pod(namespace, pod, false) {
            Ok(read) => {
                failing = None;
                if let Some(end) = holder_up(&read, helper) {
                    return end;
                }
            }
            // Gone, or out of reach for a minute: else asked again.
            Err(e) if e.to_string().contains("NotFound") => return Err(e),
            Err(e) if failing.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(60) => return Err(e),
            Err(_) => {}
        }
        std::thread::sleep(LOOK);
    }
}

/// What `END` found of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    /// The command never ran.
    Never,
    /// Whether it did can't be told: `/tmp` can't be written there.
    Unknown,
    /// It still ran, and was told to end.
    Alive,
    /// It had ended by itself.
    Over,
}

fn left_of(out: &[u8]) -> Option<Left> {
    match out.split(u8::is_ascii_whitespace).next()? {
        b"never" => Some(Left::Never),
        b"unknown" => Some(Left::Unknown),
        b"alive" => Some(Left::Alive),
        b"over" => Some(Left::Over),
        _ => None,
    }
}

/// Ends what the session left in `helper`, then `helper` itself (`END`).
fn end_holder(namespace: &str, pod: &str, helper: &str) -> Option<Left> {
    let args = ["exec", NODE, "timeout", "-s", "KILL", "12", "kubectl", "exec", "--namespace", namespace, pod, "--container", helper, "--", "/bin/sh", "-c", END];
    // The holder's end can kill this exec too: what it printed counts.
    left_of(&run_bounded(&args).ok()?.1)
}

/// The exit code of a session that ended by itself: `kubectl exec`'s `code` is
/// the command's, unless what `END` found says kubectl itself failed.
fn verdict(code: i32, left: Option<Left>) -> io::Result<i32> {
    let why = match left {
        _ if code == 0 => return Ok(0),
        Some(Left::Never) => "the command did not run in the debug container",
        Some(Left::Alive) => "the connection to the command was lost; it has been told to end",
        // kubectl's own failures are 1, and there is nothing to ask.
        None if code == 1 => "the debug container is gone or out of reach: the command's end is not known",
        _ => return Ok(code),
    };
    Err(io::Error::other(why))
}

/// Told to end by `signal`: ending kubectl would leave the command running in
/// the pod, so it is ended there, with its container, and what became of it is
/// said.
fn end_in_pod(namespace: &str, pod: &str, helper: &str) -> Option<Left> {
    let state = || get_pod(namespace, pod, true).ok().map(|p| ephemeral_state(&p, helper));
    let mut now = state();
    let mut left = None;
    if matches!(now, None | Some(Ephemeral::Running)) {
        left = end_holder(namespace, pod, helper);
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            now = state();
            if now != Some(Ephemeral::Running) || Instant::now() > until {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    let became = match now {
        Some(Ephemeral::Exited(_)) => "has ended",
        Some(Ephemeral::Running) => "is still running",
        Some(Ephemeral::Waiting { .. }) => "has not started, and ends by itself a minute after it does,",
        Some(Ephemeral::Absent) => "was never added",
        None => "may still be running",
    };
    // Not eprintln!: after a hang-up there is no terminal to write to.
    let _ = writeln!(io::stderr(), "kiri: {helper} {became} in pod {namespace}/{pod}");
    left
}

/// Whether a debug container of `pod` runs as root: it takes the pod's user,
/// not the container's.
fn runs_as_root(pod: &Value) -> bool {
    let security = &pod["spec"]["securityContext"];
    security["runAsUser"].as_u64().map_or(security["runAsNonRoot"] != true, |user| user == 0)
}

/// The pod's debug containers that still run though their sessions are gone.
fn orphans(pod: &Value, abandoned: impl Fn(&str) -> bool) -> Vec<String> {
    let running = pod["status"]["ephemeralContainerStatuses"].as_array().into_iter().flatten().filter(|c| c["state"]["running"].is_object());
    running.filter_map(|c| c["name"].as_str()).filter(|name| name.starts_with("kiri-debug-") && abandoned(name)).map(str::to_owned).collect()
}

pub(super) fn debug(namespace: &str, pod: &str, wanted: Option<&str>, options: &Options, tty: bool) -> io::Result<i32> {
    let running = output(&["container", "inspect", "--format", "{{.State.Running}}", NODE]);
    if !running.is_ok_and(|o| o.trim_ascii() == b"true") {
        return Err(io::Error::other("Kiri's Kubernetes is not running: `kiri k8s start`"));
    }
    let read = get_pod(namespace, pod, false)?;
    // A killed session's command would run there until the pod goes.
    for orphan in orphans(&read, |name| locked(name) == Some(false)) {
        end_holder(namespace, pod, &orphan);
        let _ = std::fs::remove_file(lock_path(&orphan));
    }
    let container = pick_container(&read, wanted).map_err(io::Error::other)?;
    // Another's image the cluster pulls; Kiri's own it is given.
    let (image, loaded) = match &options.toolbox {
        Some(image) => (image.clone(), false),
        None => (load(&toolbox::ensure(options.rebuild)?)?, true),
    };
    // Marked: its lock file is how a later session finds it orphaned, so no
    // sweep takes it for a finished one's.
    let helper = format!("{}-pod", random_name());
    let _lock = Lock::new(&helper);
    say!("kiri: adding the ephemeral container {helper} to pod {namespace}/{pod}; Kubernetes keeps its record until the pod goes");
    if !loaded {
        say!(
            "kiri: waiting for it (the cluster pulls its image the first time; `kubectl --context {} describe pod -n {namespace} {pod}` says why if it stays)",
            crate::flavor::CONTEXT.get()
        );
    }
    let cmd = &options.cmd;
    // `loaded`: Kiri's own toolbox, with its shell.
    let shell = if loaded { shell_env("pod", &image_of(&read, &container), tty, !cmd.is_empty()) } else { Vec::new() };
    // Not ended by a signal: whether the pod got it has to be known.
    bounded(&kubectl_debug_args(namespace, pod, &container, &container_id(&read, &container), &helper, &image, loaded.then_some(shell.as_slice())))?;
    let up = await_holder(namespace, pod, &helper);
    if let Some(signal) = pending() {
        end_in_pod(namespace, pod, &helper);
        return Ok(128 + signal);
    }
    up?;
    if tty && cmd.is_empty() && !loaded {
        banner(runs_as_root(&read), "changes there are the running container's own");
    }
    let mut child = spawn(&mut docker(&kubectl_exec_args(namespace, pod, &helper, tty, cmd))?)?;
    // With a terminal, Ctrl-C is the command's own.
    let ending = || if tty { told_to_end() } else { pending() };
    let mut ended = None;
    let status = supervise(&mut child, || {
        if let Some(signal) = ending() {
            ended = Some((signal, end_in_pod(namespace, pod, &helper)));
        }
        ended.is_some()
    })?;
    // It may have ended on the same signal before the last turn saw it.
    if ended.is_none() {
        ended = ending().map(|signal| (signal, end_in_pod(namespace, pod, &helper)));
    }
    let code = exit_code(status);
    if let Some((signal, left)) = ended {
        // One that had ended by itself keeps its code through a Ctrl-C.
        return Ok(if signal == INT && left == Some(Left::Over) { code } else { 128 + signal });
    }
    forget_int();
    let left = end_holder(namespace, pod, &helper);
    match told_to_end() {
        Some(signal) => Ok(128 + signal),
        None => verdict(code, left),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::words;
    #[cfg(unix)]
    use super::super::tests::{scripts_folder, sh};
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::process::Command;

    fn pod(containers: &[&str]) -> Value {
        json!({
            "metadata": {"name": "web"},
            "spec": {"containers": containers.iter().map(|c| json!({"name": c})).collect::<Vec<_>>()},
            "status": {"containerStatuses": containers.iter().map(|c| json!({"name": c, "state": {"running": {}}})).collect::<Vec<_>>()},
        })
    }

    #[test]
    fn only_a_gone_sessions_running_debug_container_is_an_orphan() {
        let running = |name: &str| json!({"name": name, "state": {"running": {}}});
        let read = json!({"status": {"ephemeralContainerStatuses": [
            running("kiri-debug-gone"), running("kiri-debug-live"), running("another"),
            {"name": "kiri-debug-over", "state": {"terminated": {"exitCode": 0}}},
        ]}});
        assert_eq!(orphans(&read, |name| name != "kiri-debug-live"), ["kiri-debug-gone"]);
        assert!(orphans(&json!({}), |_| true).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_pods_command_is_ended_by_its_pid_and_never_pid_1() {
        let dir = scripts_folder();
        let at = dir.display();
        std::fs::create_dir(dir.join("4242")).unwrap();
        std::fs::create_dir(dir.join("1")).unwrap();
        let end = END.replace("/tmp/kiri-debug", &format!("{at}/kiri-debug")).replace("-w /tmp", &format!("-w {at}")).replace("/proc", &at.to_string()).replace("sleep 1", ":");
        let script = format!("kill() {{ echo \"kill $*\" >&2; }}\n{end}");
        for (pid, holder, said, killed) in [
            (Some("4242"), "77", "alive", "kill -TERM 4242\nkill -TERM 77\n"),
            (Some("5"), "77", "over", "kill -TERM 77\n"),
            (Some("1"), "1", "over", ""),
            (Some("x"), "", "over", ""),
            (None, "77", "never", "kill -TERM 77\n"),
        ] {
            match pid {
                Some(pid) => std::fs::write(dir.join("kiri-debug.pid"), pid).unwrap(),
                None => std::fs::remove_file(dir.join("kiri-debug.pid")).unwrap(),
            }
            std::fs::write(dir.join("kiri-debug.holder"), holder).unwrap();
            let (out, err) = sh(&dir, &script, &[], &[], "");
            assert_eq!(out, format!("{said}\n"), "{pid:?}: {err}");
            let kills: String = err.lines().filter(|l| l.starts_with("kill ")).map(|l| format!("{l}\n")).collect();
            assert_eq!(kills, killed, "{pid:?} {holder:?}");
            assert_eq!(left_of(out.as_bytes()), left_of(said.as_bytes()));
        }
        // Where nothing can be written, the lack of a PID says nothing.
        let script = END.replace("/tmp", "/kiri-no-such-dir");
        assert_eq!(sh(&dir, &script, &[], &[], "").0, "unknown\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_pods_holder_stays_while_anything_else_runs_beside_it() {
        let dir = scripts_folder();
        let at = dir.display();
        std::fs::write(dir.join("own"), "0::/\n").unwrap();
        for (pid, cgroup) in [("7", "0::/\n"), ("8", "0::/../other\n")] {
            std::fs::create_dir(dir.join(pid)).unwrap();
            std::fs::write(dir.join(pid).join("cgroup"), cgroup).unwrap();
        }
        let quick = HOLDER
            .replace("/tmp/kiri-debug", &format!("{at}/kiri-debug"))
            .replace("/proc/$$/cgroup", &format!("{at}/own"))
            .replace("/proc/", &format!("{at}/"))
            .replace("-lt 60", "-lt 3")
            .replace("sleep 1", "sleep 0.05");
        let start = || Command::new("/bin/sh").args(["-c", &quick]).spawn().unwrap();
        let mut held = start();
        std::thread::sleep(Duration::from_millis(800));
        assert!(held.try_wait().unwrap().is_none(), "a session runs beside it");
        // TERM ends it at once.
        assert!(Command::new("kill").arg(std::fs::read_to_string(dir.join("kiri-debug.holder")).unwrap().trim()).status().unwrap().success());
        assert!(held.wait().unwrap().success());
        let mut held = start();
        std::thread::sleep(Duration::from_millis(300));
        std::fs::remove_dir_all(dir.join("7")).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while held.try_wait().unwrap().is_none() {
            assert!(Instant::now() < until, "it stays with nothing beside it");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(held.wait().unwrap().success());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pods_exit_code_is_the_commands_unless_kubectl_failed() {
        for left in [None, Some(Left::Never), Some(Left::Alive), Some(Left::Over), Some(Left::Unknown)] {
            assert_eq!(verdict(0, left).unwrap(), 0, "{left:?}");
        }
        for code in [1, 7, 137] {
            assert_eq!(verdict(code, Some(Left::Over)).unwrap(), code);
            assert_eq!(verdict(code, Some(Left::Unknown)).unwrap(), code);
            assert!(verdict(code, Some(Left::Never)).unwrap_err().to_string().contains("did not run"));
            assert!(verdict(code, Some(Left::Alive)).unwrap_err().to_string().contains("was lost"));
        }
        assert_eq!(verdict(137, None).unwrap(), 137);
        assert!(verdict(1, None).is_err());
        assert_eq!(left_of(b"alive\n"), Some(Left::Alive));
        assert_eq!(left_of(b""), None);
        assert_eq!(left_of(b"sh: cat: not found"), None);
    }

    #[test]
    fn a_pods_container_is_the_named_or_only_one() {
        assert_eq!(pick_container(&pod(&["nginx"]), None).unwrap(), "nginx");
        assert_eq!(pick_container(&pod(&["a", "b"]), Some("b")).unwrap(), "b");
        assert!(pick_container(&pod(&["a", "b"]), None).unwrap_err().contains("(a, b)"));
        let mut two = pod(&["a", "b"]);
        two["metadata"]["namespace"] = json!("shop");
        assert!(pick_container(&two, None).unwrap_err().contains("k8s://shop/web/CONTAINER"));
        let none = pick_container(&pod(&[]), None).unwrap_err();
        assert!(none.ends_with("has no containers"), "{none}");
        assert!(pick_container(&pod(&["a", "b"]), Some("c")).unwrap_err().contains("it has: a, b"));
        for field in ["hostPID", "shareProcessNamespace"] {
            let mut p = pod(&["a"]);
            p["spec"][field] = json!(true);
            assert!(pick_container(&p, None).unwrap_err().contains(field));
        }
        let mut p = pod(&["a"]);
        p["status"]["containerStatuses"][0]["state"] = json!({"waiting": {"reason": "CrashLoopBackOff"}});
        assert!(pick_container(&p, None).unwrap_err().contains("not running"));
        let mut p = pod(&["a"]);
        p["spec"]["initContainers"] = json!([{"name": "proxy", "restartPolicy": "Always"}, {"name": "setup"}]);
        p["status"]["initContainerStatuses"] = json!([{"name": "proxy", "state": {"running": {}}}]);
        assert_eq!(pick_container(&p, Some("proxy")).unwrap(), "proxy");
        assert_eq!(pick_container(&p, None).unwrap(), "a");
        assert!(pick_container(&p, Some("setup")).is_err());
    }

    #[test]
    fn kubernetes_reads_the_holder_back_as_it_is_written() {
        let shell = ["KIRI_DEBUG_MODE=real".to_owned()];
        let args = |loaded| kubectl_debug_args("shop", "web", "nginx", "abc123", "kiri-debug-1", "img", loaded);
        let made = args(None);
        let dash = made.iter().position(|a| a == "--").unwrap();
        assert_eq!(made[dash + 1..], words(&["/bin/sh", "-c", &HOLDER.replace('$', "$$"), "kiri-debug-hold"]));
        // Kiri's toolbox is in the node: never asked of a registry.
        let ours = args(Some(&shell[..]));
        assert!(ours.contains(&"--image-pull-policy=Never".to_owned()) && ours.contains(&"--env=KIRI_DEBUG_MODE=real".to_owned()), "{ours:?}");
        assert!(!made.contains(&"--image-pull-policy=Never".to_owned()), "{made:?}");
    }

    #[test]
    fn only_an_unused_toolbox_of_ours_leaves_the_node() {
        let loaded = |release: u8| format!("kiri.invalid/debug-toolbox:{release}-0123abcd-0123456789ab");
        let [unused, used, current, theirs] = [1, 2, 3, 4].map(loaded);
        let images = format!("{unused}\n{used}\n{current}\n{theirs}\nkiri.invalid/debug-toolbox:mine\ndocker.io/library/alpine:3\n");
        let containers = format!("CONTAINER IMAGE RUNTIME\nabc {used} io.containerd.runc.v2\n");
        assert_eq!(older(&images, &containers, &current, |image| image != theirs), [unused]);
    }

    #[test]
    fn the_ephemeral_containers_end_is_read_from_the_pod() {
        let mut p = pod(&["a"]);
        assert_eq!(ephemeral_state(&p, "h"), Ephemeral::Absent);
        p["spec"]["ephemeralContainers"] = json!([{"name": "h"}]);
        let waiting = |reason: &str, message: &str| Ephemeral::Waiting { reason: reason.into(), message: message.into() };
        assert_eq!(ephemeral_state(&p, "h"), waiting("not started", ""));
        p["status"]["ephemeralContainerStatuses"] = json!([{"name": "h", "state": {"waiting": {"reason": "ErrImagePull", "message": "not found"}}}]);
        assert_eq!(ephemeral_state(&p, "h"), waiting("ErrImagePull", "not found"));
        p["status"]["ephemeralContainerStatuses"][0]["state"] = json!({"running": {}});
        assert_eq!(ephemeral_state(&p, "h"), Ephemeral::Running);
        p["status"]["ephemeralContainerStatuses"][0]["state"] = json!({"terminated": {"exitCode": 7}});
        assert_eq!(ephemeral_state(&p, "h"), Ephemeral::Exited(7));
    }

    #[test]
    fn a_debug_container_that_wont_run_is_not_waited_for() {
        let mut p = pod(&["a"]);
        p["spec"]["ephemeralContainers"] = json!([{"name": "h"}]);
        assert!(holder_up(&p, "h").is_none());
        for (field, value) in [("phase", "Succeeded"), ("phase", "Failed")] {
            let mut over = p.clone();
            over["status"][field] = json!(value);
            assert!(holder_up(&over, "h").unwrap().is_err(), "{value}");
        }
        let mut over = p.clone();
        over["metadata"]["deletionTimestamp"] = json!("2026-01-02T03:04:05Z");
        assert!(holder_up(&over, "h").unwrap().is_err());
        let state = |s: Value| {
            let mut p = p.clone();
            p["status"]["ephemeralContainerStatuses"] = json!([{"name": "h", "state": s}]);
            holder_up(&p, "h").map(|r| r.map_err(|e| e.to_string()))
        };
        assert_eq!(state(json!({"running": {}})), Some(Ok(())));
        assert_eq!(state(json!({"waiting": {"reason": "ContainerCreating"}})), None);
        assert!(state(json!({"waiting": {"reason": "ErrImagePull", "message": "not found"}})).unwrap().unwrap_err().contains("ErrImagePull: not found"));
        assert!(state(json!({"terminated": {"exitCode": 127}})).unwrap().unwrap_err().contains("exit 127"));
        assert!(holder_up(&pod(&["a"]), "h").unwrap().is_err());
    }
}

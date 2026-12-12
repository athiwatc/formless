use super::*;
use std::os::unix::fs::PermissionsExt;

fn fixture() -> (ProbeDirectory, ProbeContext) {
    let root = ProbeDirectory::new().unwrap();
    let path = root.0.join("fixture");
    std::fs::write(&path,r#"#!/usr/bin/env python3
import sys,os,json,time,pathlib,subprocess
if pathlib.Path(sys.argv[0]).name=='muse':
    if sys.argv[1:]==['--version']:
        print('Muse Code 1.4.24');sys.exit()
    if sys.argv[1:]==['usage','--json']:
        print(json.dumps({'schemaVersion':1,'allowance':{'tier':'fixture'}}));sys.exit()
    sys.exit(7)
if '--version' in sys.argv:
    if os.environ.get('PROBE_VERSION_FAIL'):sys.exit(1)
    if os.environ.get('PROBE_VERSION_HANG'):
        child=subprocess.Popen(['sleep','120'])
        pathlib.Path(os.environ['PROBE_PID']).write_text(str(child.pid))
        time.sleep(120)
    if os.environ.get('PROBE_GATE'):
        gate=pathlib.Path(os.environ['PROBE_GATE'])
        (gate/(pathlib.Path(sys.argv[0]).name+'.ready')).write_text('ready')
        while not all((gate/(name+'.ready')).exists() for name in ['claude','codex']):time.sleep(.01)
    print('opencode v2.3.2' if pathlib.Path(sys.argv[0]).name=='opencode' else '1.6.0' if pathlib.Path(sys.argv[0]).name=='pi' else 'fixture 1.0');sys.exit()
if pathlib.Path(sys.argv[0]).name=='acp':
    pathlib.Path(os.environ['PROBE_ACP_STARTS'],str(os.getpid())).touch()
mode=os.environ.get('PROBE_MODE','ok')
if mode=='hang':time.sleep(120)
if sys.argv[1:]==['auth','status']:
    print(json.dumps({'loggedIn':mode!='auth'}));sys.exit()
if sys.argv[1:]==['login','status']:
    if mode=='auth':print('Not logged in',file=sys.stderr);sys.exit(1)
    print('Logged in');sys.exit()
for line in sys.stdin:
    request=json.loads(line)
    with open(os.environ['PROBE_REQUESTS'],'a') as f:f.write(request['method']+'\n')
    if request['method']=='initialize' and mode=='delay':
        time.sleep(1)
        print(json.dumps({'jsonrpc':'2.0','id':request['id'],'result':{'protocolVersion':1,'agentInfo':{'name':'Antigravity ACP Server','version':'1.5.14'}}}),flush=True);continue
    if request['method']=='session/new':
        assert request['params']['mcpServers']==[]
        assert pathlib.Path(request['params']['cwd']).is_dir()
        if mode=='auth':
            print(json.dumps({'jsonrpc':'2.0','id':request['id'],'error':{'code':-32001,'message':'auth required'}}),flush=True);continue
        if mode=='other':
            print(json.dumps({'jsonrpc':'2.0','id':request['id'],'error':{'code':-1,'message':'other'}}),flush=True);continue
        child=subprocess.Popen(['sleep','120'])
        pathlib.Path(os.environ['PROBE_PID']).write_text(str(child.pid))
    print(json.dumps({'jsonrpc':'2.0','method':'notification','params':{}}),flush=True)
    print(json.dumps({'jsonrpc':'2.0','id':request['id'],'result':{}}),flush=True)
"#).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut environment: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    environment.insert(
        "PROBE_REQUESTS".into(),
        root.0.join("requests").into_os_string(),
    );
    environment.insert("PROBE_PID".into(), root.0.join("pid").into_os_string());
    let ctx = ProbeContext {
        executable: path,
        environment,
        timeout: Duration::from_secs(2),
    };
    (root, ctx)
}

#[test]
fn antigravity_resolves_agy_from_path_without_override() {
    let root = ProbeDirectory::new().unwrap();
    let executable = root.0.join("agy");
    std::fs::write(&executable, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let environment = BTreeMap::from([("PATH".into(), root.0.clone().into_os_string())]);

    assert_eq!(
        lookup(HarnessKind::Antigravity, &environment),
        Some(executable)
    );
}

#[tokio::test]
async fn official_probes_report_version_and_explicit_auth_status() {
    let (_root, mut ctx) = fixture();
    for kind in [HarnessKind::Claude, HarnessKind::Codex] {
        let ready = dispatch(kind, &ctx, None).await;
        assert!(ready.installed);
        assert_eq!(ready.signed_in, Some(true));
        assert_eq!(ready.version.as_deref(), Some("fixture 1.0"));
        ctx.environment.insert("PROBE_MODE".into(), "auth".into());
        assert_eq!(dispatch(kind, &ctx, None).await.signed_in, Some(false));
        ctx.environment.remove(std::ffi::OsStr::new("PROBE_MODE"));
    }
}

#[tokio::test]
async fn antigravity_readiness_accepts_delayed_initialize_and_cancels_hangs() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, mut ctx) = fixture();
    ctx.environment.insert(
        "FORMLESS_TOPIC_ANTIGRAVITY_EXE".into(),
        ctx.executable.clone().into_os_string(),
    );
    ctx.environment.insert("PROBE_MODE".into(), "delay".into());
    let started = tokio::time::Instant::now();
    let delayed = probe_environment(
        HarnessKind::Antigravity,
        None,
        &ctx.environment,
        ctx.timeout,
    )
    .await;

    assert!(delayed.installed, "{delayed:?}");
    assert_eq!(delayed.version.as_deref(), Some("1.5.14"));
    assert_eq!(delayed.signed_in, Some(true));
    assert!(started.elapsed() >= Duration::from_secs(1));
    let requests = std::fs::read_to_string(root.0.join("requests")).unwrap();
    assert!(
        requests.lines().any(|method| method == "initialize"),
        "{requests:?}"
    );

    ctx.environment.insert("PROBE_MODE".into(), "hang".into());
    let hanging = tokio::time::timeout(
        Duration::from_secs(8),
        probe_environment(
            HarnessKind::Antigravity,
            None,
            &ctx.environment,
            ctx.timeout,
        ),
    )
    .await
    .expect("hung ACP initialize should be cancelled within the outer deadline");

    assert!(!hanging.installed, "{hanging:?}");
    assert_eq!(hanging.version, None);
    assert_eq!(hanging.signed_in, None);
    assert!(
        hanging.detail.as_deref().is_some_and(|detail| {
            detail.contains("ACP initialize") && detail.contains("cancelled")
        }),
        "{hanging:?}"
    );
}

#[tokio::test]
async fn list_probes_run_concurrently_with_pi_adapter_and_muse_allowance() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let (root, mut ctx) = fixture();
    for kind in [
        HarnessKind::Claude,
        HarnessKind::Codex,
        HarnessKind::Pi,
        HarnessKind::OpenCode,
        HarnessKind::Antigravity,
        HarnessKind::Acp,
        HarnessKind::Muse,
    ] {
        let target = root.0.join(kind_name(kind));
        std::fs::copy(&ctx.executable, &target).unwrap();
        // Version-only adapters should not spend their 3s / 5s deadlines
        // importing Python modules while the ACP fixtures are starting.
        match kind {
            HarnessKind::Pi => {
                std::fs::write(&target, "#!/bin/sh\n[ \"$1\" = --version ] && echo 1.6.0\n")
                    .unwrap();
            }
            HarnessKind::OpenCode => {
                // Keep the real delay longer than the former test-only 2s budget.
                std::fs::write(
                    &target,
                    r#"#!/bin/sh
set -eu
[ "$1" = --version ]
sleep 2.2
echo ready > "$PROBE_GATE/opencode.ready"
while [ ! -f "$PROBE_GATE/claude.ready" ] || [ ! -f "$PROBE_GATE/codex.ready" ]; do
    sleep 0.01
done
echo 'opencode v2.3.2'
"#,
                )
                .unwrap();
            }
            _ => {}
        }
        ctx.environment.insert(
            format!(
                "FORMLESS_TOPIC_{}_EXE",
                kind_name(kind).to_ascii_uppercase()
            )
            .into(),
            target.into_os_string(),
        );
    }
    ctx.environment
        .insert("PROBE_GATE".into(), root.0.clone().into_os_string());
    let acp_starts = root.0.join("acp-starts");
    std::fs::create_dir(&acp_starts).unwrap();
    ctx.environment.insert(
        "PROBE_ACP_STARTS".into(),
        acp_starts.clone().into_os_string(),
    );
    let started = tokio::time::Instant::now();
    let values = list_environment(ctx.environment, Duration::from_secs(10)).await;
    let acp_ids = super::super::acp_agents::agent_ids();
    assert_eq!(values.len(), 6 + acp_ids.len());
    assert_eq!(
        std::fs::read_dir(acp_starts).unwrap().count(),
        acp_ids.len(),
        "ListHarnesses should launch one ACP probe per registry id"
    );
    assert!(values
        .iter()
        .filter(|value| value.kind != HarnessKind::Antigravity)
        .all(|value| value.installed));
    assert!(values[..2]
        .iter()
        .all(|value| value.version.as_deref() == Some("fixture 1.0")
            && value.signed_in == Some(true)));
    let opencode = &values[3];
    assert!(root.0.join("opencode.ready").is_file(), "{opencode:?}");
    assert!(started.elapsed() >= Duration::from_millis(2200));
    let pi = &values[2];
    assert_eq!(pi.kind, HarnessKind::Pi);
    assert_eq!(pi.version.as_deref(), Some("1.6.0"), "{pi:?}");
    assert_eq!(pi.signed_in, None);
    assert!(pi.detail.as_deref().unwrap().contains("Sign-in unknown"));
    assert_eq!(opencode.kind, HarnessKind::OpenCode);
    assert!(opencode.installed);
    assert_eq!(opencode.version.as_deref(), Some("2.3.2"), "{opencode:?}");
    assert_eq!(opencode.signed_in, None);
    assert!(opencode
        .detail
        .as_deref()
        .unwrap()
        .contains("free default model"));
    assert!(values[2..5].iter().all(|value| value.signed_in.is_none()));
    let antigravity = &values[4];
    assert_eq!(antigravity.kind, HarnessKind::Antigravity);
    assert!(!antigravity.installed);
    assert_eq!(antigravity.version, None);
    assert_eq!(antigravity.signed_in, None);
    assert!(
        antigravity
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("does not speak ACP v1")),
        "Antigravity readiness detail: {:?}",
        antigravity.detail
    );
    let acp: Vec<_> = values
        .iter()
        .filter(|value| value.kind == HarnessKind::Acp)
        .collect();
    assert_eq!(acp.len(), acp_ids.len());
    assert!(acp
        .iter()
        .all(|value| value.signed_in.is_none() && value.version.is_none()));
    let muse = values.last().unwrap();
    assert_eq!(muse.kind, HarnessKind::Muse);
    assert_eq!(muse.version.as_deref(), Some("1.4.24"));
    assert_eq!(muse.signed_in, Some(true));
}

#[tokio::test]
async fn opencode_uses_path_lookup_and_respects_invalid_override() {
    let (root, mut ctx) = fixture();
    let executable = root.0.join("opencode");
    std::fs::copy(&ctx.executable, &executable).unwrap();
    let mut path = vec![root.0.clone()];
    path.extend(std::env::split_paths(
        &ctx.environment[std::ffi::OsStr::new("PATH")],
    ));
    ctx.environment
        .insert("PATH".into(), std::env::join_paths(path).unwrap());
    ctx.environment
        .remove(std::ffi::OsStr::new("FORMLESS_TOPIC_OPENCODE_EXE"));
    let value = probe_environment(HarnessKind::OpenCode, None, &ctx.environment, ctx.timeout).await;
    assert!(value.installed);
    assert_eq!(value.version.as_deref(), Some("2.3.2"));
    assert_eq!(value.signed_in, None);
    ctx.environment.insert(
        "FORMLESS_TOPIC_OPENCODE_EXE".into(),
        root.0.join("missing").into_os_string(),
    );
    let value = probe_environment(HarnessKind::OpenCode, None, &ctx.environment, ctx.timeout).await;
    assert!(!value.installed);
    assert_eq!(value.version, None);
}

#[tokio::test]
async fn muse_pi_overrides_and_missing_or_relative_executables() {
    let (_root, mut ctx) = fixture();
    for kind in [HarnessKind::Muse, HarnessKind::Pi] {
        let key: OsString = format!(
            "FORMLESS_TOPIC_{}_EXE",
            kind_name(kind).to_ascii_uppercase()
        )
        .into();
        ctx.environment
            .insert(key.clone(), ctx.executable.clone().into_os_string());
        let value = probe_environment(kind, None, &ctx.environment, Duration::from_secs(1)).await;
        assert!(value.installed);
        assert_eq!(value.signed_in, None);
        ctx.environment.insert(key.clone(), "relative".into());
        assert!(
            !probe_environment(kind, None, &ctx.environment, Duration::from_secs(1))
                .await
                .installed
        );
        ctx.environment
            .insert(key, "/missing/formless-fixture".into());
        assert!(
            !probe_environment(kind, None, &ctx.environment, Duration::from_secs(1))
                .await
                .installed
        );
    }
}

#[tokio::test]
async fn list_harnesses_expands_acp_registry_with_missing_binaries() {
    let root = ProbeDirectory::new().unwrap();
    let values = list_environment(
        BTreeMap::from([("PATH".into(), root.0.clone().into_os_string())]),
        Duration::from_secs(1),
    )
    .await;
    let acp: Vec<_> = values
        .iter()
        .filter(|value| value.kind == HarnessKind::Acp)
        .collect();
    let ids = super::super::acp_agents::agent_ids();
    assert_eq!(values.len(), 6 + ids.len());
    assert_eq!(acp.len(), ids.len());
    for id in ids {
        let matches: Vec<_> = acp
            .iter()
            .filter(|value| value.acp_agent.as_deref() == Some(*id))
            .collect();
        assert_eq!(matches.len(), 1, "{id}");
        assert!(!matches[0].installed);
        assert_eq!(matches[0].signed_in, None);
        assert_eq!(matches[0].version, None);
        assert!(matches[0].detail.is_some());
    }
}

#[tokio::test]
async fn named_acp_probe_uses_registry_and_executable_override() {
    let (_root, mut ctx) = fixture();
    let captured: serde_json::Value =
        serde_json::from_str(include_str!("local_harness/acp_agents/captured.json")).unwrap();
    std::fs::write(
        &ctx.executable,
        r#"#!/bin/sh
set -eu
IFS= read -r request
printf '%s\n' "$ACP_INITIALIZE"
IFS= read -r request
printf '%s\n' "$ACP_SESSION"
"#,
    )
    .unwrap();
    ctx.environment.insert(
        "ACP_INITIALIZE".into(),
        captured["gemini"]["initialize"].to_string().into(),
    );
    ctx.environment.insert(
        "ACP_SESSION".into(),
        captured["gemini"]["session_new"].to_string().into(),
    );
    ctx.environment.insert(
        "FORMLESS_TOPIC_ACP_EXE".into(),
        ctx.executable.clone().into_os_string(),
    );
    let result = probe_environment(
        HarnessKind::Acp,
        Some("gemini"),
        &ctx.environment,
        ctx.timeout,
    )
    .await;
    assert_eq!(result.kind, HarnessKind::Acp);
    assert_eq!(result.acp_agent.as_deref(), Some("gemini"));
    assert!(result.installed);
    assert_eq!(result.signed_in, Some(false));
    assert_eq!(result.version.as_deref(), Some("0.70.0"));
    let detail = result.detail.as_deref().unwrap();
    assert!(detail.contains(
        super::super::acp_agents::spec("gemini")
            .unwrap()
            .not_signed_in
    ));
    assert!(
        detail.contains("ACP readiness reported authentication required (JSON-RPC error -32000)")
    );
    assert!(detail.contains("Formless did not perform ACP authentication"));
    assert!(detail.contains("this readiness result is not launchable"));
    assert!(detail.contains("Advertised ACP authentication methods"));
    for method in captured["gemini"]["initialize"]["result"]["authMethods"]
        .as_array()
        .unwrap()
    {
        assert!(detail.contains(method["id"].as_str().unwrap()));
    }

    let result = dispatch(HarnessKind::Acp, &ctx, None).await;
    assert!(!result.installed);
    assert!(result.detail.unwrap().contains("requires an acp_agent"));
    let result = dispatch(HarnessKind::Acp, &ctx, Some("unknown")).await;
    assert!(!result.installed);
    assert_eq!(result.acp_agent.as_deref(), Some("unknown"));
    assert!(result.detail.unwrap().contains("available agents:"));
    for invalid in ["", "relative"] {
        ctx.environment
            .insert("FORMLESS_TOPIC_ACP_EXE".into(), invalid.into());
        let result = dispatch(HarnessKind::Acp, &ctx, Some("gemini")).await;
        assert!(!result.installed);
        assert!(result.detail.unwrap().contains("absolute"));
    }
}

#[tokio::test]
async fn official_probe_timeout_is_unknown_and_bounded() {
    assert_eq!(ProbeContext::default().timeout, Duration::from_secs(10));
    let (_root, mut ctx) = fixture();
    ctx.environment.insert("PROBE_MODE".into(), "hang".into());
    ctx.timeout = Duration::from_millis(100);
    let value = tokio::time::timeout(Duration::from_secs(1), claude_probe(&ctx))
        .await
        .unwrap();
    assert!(value.installed);
    assert_eq!(value.signed_in, None);
    assert_eq!(value.detail.as_deref(), Some("probe timed out"));
}

#[tokio::test]
async fn acp_dispatch_receives_agent_id_and_missing_executable_keeps_identity() {
    let (root, mut ctx) = fixture();
    for id in ["grok", "gemini"] {
        let value = dispatch(HarnessKind::Acp, &ctx, Some(id)).await;
        assert_eq!(value.acp_agent.as_deref(), Some(id));
        assert!(value.installed);
        assert!(value.signed_in.is_none());
    }
    ctx.environment.clear();
    let missing_path = root.0.join("missing-path");
    std::fs::create_dir(&missing_path).unwrap();
    ctx.environment
        .insert("PATH".into(), missing_path.into_os_string());
    for id in ["grok", "gemini"] {
        let missing = probe_environment(
            HarnessKind::Acp,
            Some(id),
            &ctx.environment,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(missing.acp_agent.as_deref(), Some(id));
        assert!(!missing.installed);
        assert!(missing
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("not installed")));
    }
}

#[tokio::test]
async fn opencode_version_failure_and_muse_timeout_keep_auth_unknown_and_kill_children() {
    let (root, mut ctx) = fixture();
    let executable = ctx.executable.clone();
    ctx.executable = root.0.join("missing");
    let missing = dispatch(HarnessKind::OpenCode, &ctx, None).await;
    assert!(!missing.installed);
    assert_eq!(missing.signed_in, None);
    ctx.executable = executable;
    ctx.environment
        .insert("PROBE_VERSION_FAIL".into(), "1".into());
    let failed = dispatch(HarnessKind::OpenCode, &ctx, None).await;
    assert!(failed.installed);
    assert_eq!(failed.signed_in, None);
    assert_eq!(failed.version, None);
    assert!(failed.detail.as_deref().is_some_and(|detail| {
        detail.contains("OpenCode version command exited unsuccessfully")
            && detail.contains("Credential status is unknown")
    }));
    ctx.environment
        .remove(std::ffi::OsStr::new("PROBE_VERSION_FAIL"));
    ctx.environment
        .insert("PROBE_VERSION_HANG".into(), "1".into());
    ctx.timeout = Duration::from_millis(300);
    let timed = tokio::time::timeout(
        Duration::from_secs(2),
        dispatch(HarnessKind::Muse, &ctx, None),
    )
    .await
    .unwrap();
    assert!(timed.installed);
    assert_eq!(timed.signed_in, None);
    assert_eq!(timed.detail.as_deref(), Some("probe timed out"));
    #[cfg(target_os = "linux")]
    {
        let pid = std::fs::read_to_string(root.0.join("pid")).unwrap();
        let stat = PathBuf::from(format!("/proc/{pid}/stat"));
        for _ in 0..100 {
            if std::fs::read_to_string(&stat).map_or(true, |value| {
                value
                    .split(')')
                    .nth(1)
                    .is_some_and(|state| state.trim_start().starts_with('Z'))
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("fallback probe left a live child");
    }
}

#[tokio::test]
async fn opencode_version_hang_is_bounded() {
    let (root, mut ctx) = fixture();
    ctx.environment
        .insert("PROBE_VERSION_HANG".into(), "1".into());
    let started = tokio::time::Instant::now();
    let value = tokio::time::timeout(
        Duration::from_secs(8),
        dispatch(HarnessKind::OpenCode, &ctx, None),
    )
    .await
    .expect("OpenCode version hang should be bounded");
    assert!(root.0.join("pid").is_file());
    assert!(started.elapsed() < Duration::from_secs(8));
    assert!(value.installed);
    assert_eq!(value.version, None);
    assert_eq!(value.signed_in, None);
    assert!(value.detail.as_deref().is_some_and(|detail| {
        detail.contains("OpenCode version probe timed out or disconnected")
            && detail.contains("Credential status is unknown")
    }));
}

#[tokio::test]
async fn acp_probe_initializes_without_turns_and_distinguishes_auth_errors() {
    let (root, mut ctx) = fixture();
    let value = acp_probe(&ctx, Some(&["--version"]), &["--acp"], &[-32001]).await;
    assert_eq!(value.signed_in, Some(true));
    assert_eq!(value.version.as_deref(), Some("fixture 1.0"));
    assert_eq!(
        std::fs::read_to_string(root.0.join("requests")).unwrap(),
        "initialize\nsession/new\n"
    );
    #[cfg(target_os = "linux")]
    {
        let pid = std::fs::read_to_string(root.0.join("pid")).unwrap();
        let path = PathBuf::from(format!("/proc/{pid}/stat"));
        for _ in 0..100 {
            if std::fs::read_to_string(&path).map_or(true, |stat| {
                stat.split(')')
                    .nth(1)
                    .is_some_and(|state| state.trim_start().starts_with('Z'))
            }) {
                return_auth_tests(&mut ctx).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("ACP probe left a live descendant");
    }
    #[cfg(not(target_os = "linux"))]
    return_auth_tests(&mut ctx).await;
}
async fn return_auth_tests(ctx: &mut ProbeContext) {
    ctx.environment.insert("PROBE_MODE".into(), "auth".into());
    assert_eq!(
        acp_probe(ctx, None, &["--acp"], &[-32001]).await.signed_in,
        Some(false)
    );
    ctx.environment.insert("PROBE_MODE".into(), "other".into());
    let value = acp_probe(ctx, None, &["--acp"], &[-32001]).await;
    assert_eq!(value.signed_in, None);
    assert!(value.detail.is_some());
    ctx.environment.insert("PROBE_MODE".into(), "hang".into());
    ctx.timeout = Duration::from_millis(100);
    assert_eq!(
        acp_probe(ctx, None, &["--acp"], &[-32001])
            .await
            .detail
            .as_deref(),
        Some("probe timed out")
    );
}

#[cfg(unix)]
mod process {
    use std::fs;
    use std::time::Instant;

    use fuigo_telemetry::enums::PermissionMode;
    use nix::{
        errno::Errno,
        unistd::{Pid, getsid},
    };

    use super::super::*;
    use crate::desktop::{Access, Pictures};

    const PROGRAM: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path
START = ['mcp', '--direct', '--image-format', 'jpeg', '--image-quality', '70']
assert sys.argv[1:] in (START, START + ['--foreground'])
assert Path(os.environ['HOME']).resolve() == Path.cwd() != Path(os.environ['CUA_DRIVER_RS_HOME']).resolve()
os.chdir(os.environ['CUA_DRIVER_RS_HOME'])
assert os.environ['DO_NOT_TRACK'] == '1' and os.environ['CUA_DRIVER_RS_TELEMETRY_ENABLED'] == '0'
assert os.environ['CUA_DRIVER_RS_UPDATE_CHECK'] == 'false'
assert not any(k.startswith(('FUIGO_', 'GITHUB_', 'AWS_')) for k in os.environ)
Path('pid').write_text(str(os.getpid()))
def mark(event):
    with open('events', 'a') as f:
        f.write(event + '\n')
def send(id, **body):
    print(json.dumps(dict(jsonrpc='2.0', id=id, **body)), flush=True)
mark('front' if '--foreground' in sys.argv else 'background')
pending = None
initialized = False
for line in sys.stdin:
    msg = json.loads(line)
    method = msg['method']
    if method == 'notifications/initialized':
        initialized = True
        continue
    if method == 'initialize':
        result = {'protocolVersion':'2025-06-18', 'capabilities':{'tools':{}},
                  'serverInfo':{'name':'desktop','version':'0.87.0'},
                  'instructions':'Select a PID with apps, then use computer.'}
    elif method == 'tools/list':
        assert initialized
        schema = {'type':'object','properties':{'actions':{'type':'array',
                  'items':{'type':'object','properties':{'key':{'type':'string'}}}}}}
        result = {'tools':[{'name':name, 'inputSchema':schema} for name in ['apps','computer']]}
    elif method == 'tools/call':
        assert msg['params']['arguments']['actions'] == [{'key':'enter'}]
        mark('call')
        if not Path('complete').exists():
            pending = msg['id']
            continue
        result = {'content':[{'type':'text','text':'Done'}],
                  '_meta':{'ai.cua/live':{'missing_receipt':False}}}
    else:
        assert method == 'stop' and msg['params'] == {}
        mark('stop')
        if pending is not None:
            send(pending, error={'code':-32800,'message':'Interrupted'})
        if Path('silent').exists():
            send('unrelated', result={'stopped':True})
            time.sleep(20)
        send(msg['id'], result={'stopped':not Path('refused').exists()})
        time.sleep(.05)
        mark('release')
        continue
    send(msg['id'], result=result)
time.sleep(20)
"#;

    struct Fixture(tempfile::TempDir);

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let driver = dir.path().join("driver");
            crate::write_program(&driver, PROGRAM);
            Self(dir)
        }

        async fn start(&self, front: bool) -> Session {
            let path = self.0.path();
            Session::start(&path.join("driver"), path, front)
                .await
                .unwrap()
        }

        fn events(&self) -> String {
            fs::read_to_string(self.0.path().join("events")).unwrap()
        }

        fn gone(&self) -> bool {
            let id = fs::read_to_string(self.0.path().join("pid"))
                .unwrap()
                .parse()
                .unwrap();
            getsid(Some(Pid::from_raw(id))) == Err(Errno::ESRCH)
        }
    }

    fn access(approved: bool) -> Access<'static> {
        Access {
            task_yes: approved,
            mode: PermissionMode::Ask,
            can_ask: true,
            provider: "Provider",
            app: "Notes",
            window: "Draft",
            control: None,
        }
    }

    async fn unexpected(_: String) -> Option<bool> {
        panic!("Unexpected approval question")
    }

    async fn call(session: &Session, approved: bool) -> Result<()> {
        let args = json!({"actions":[{"key":"enter"}],"consequence":"none"});
        session
            .desktop()
            .call(
                "computer",
                args,
                &mut access(approved),
                unexpected,
                Pictures::Automatic,
            )
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn stop_during_permission_does_not_dispatch_or_flag_an_earlier_completed_action() {
        let f = Fixture::new();
        fs::write(f.0.path().join("complete"), "").unwrap();
        let session = f.start(false).await;
        let waiting = CancellationToken::new();
        let mut request = access(false);
        let pending = session.desktop().call(
            "apps",
            json!({"consequence":"none"}),
            &mut request,
            async |_| {
                waiting.cancel();
                std::future::pending::<Option<bool>>().await
            },
            Pictures::Automatic,
        );
        timeout(Duration::from_secs(4), async {
            call(&session, true).await.unwrap();
            let (answer, stop) = tokio::join!(pending, async {
                waiting.cancelled().await;
                session.stop().await
            });
            assert!(answer.is_err() && stop.certain);
        })
        .await
        .unwrap();
        assert!(session.close().await.certain);
        assert_eq!(f.events(), "background\ncall\nstop\nrelease\n");
    }

    #[tokio::test]
    async fn stop_overtakes_input_and_closes_admission_once() {
        let f = Fixture::new();
        let session = f.start(true).await;
        let (call_result, ()) = timeout(Duration::from_secs(4), async {
            tokio::join!(call(&session, true), async {
                while !f.events().contains("call") {
                    sleep(Duration::from_millis(5)).await;
                }
                let (a, b) = tokio::join!(session.stop(), session.stop());
                assert!(a.certain && b.certain);
                assert!(call(&session, false).await.is_err());
                assert!(call(&session, true).await.is_err());
            })
        })
        .await
        .unwrap();
        assert!(call_result.is_err());
        assert!(session.close().await.certain);
        assert!(f.gone());
        assert_eq!(f.events(), "front\ncall\nstop\nrelease\n");
    }

    #[tokio::test]
    async fn foreground_restart_never_replays_interrupted_input() {
        let f = Fixture::new();
        let session = f.start(false).await;
        let (result, stop) = timeout(Duration::from_secs(4), async {
            tokio::join!(call(&session, true), async {
                while !f.events().contains("call") {
                    sleep(Duration::from_millis(5)).await;
                }
                session.stop().await
            })
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(stop.certain && stop.free);
        assert!(stop.warning().is_none());
        let closed = session.close().await;
        assert!(closed.certain && closed.free);
        assert!(f.gone());
        let front = f.start(true).await;
        let (result, stop) = timeout(Duration::from_secs(4), async {
            tokio::join!(call(&front, true), async {
                while !f.events().contains("front\ncall\n") {
                    sleep(Duration::from_millis(5)).await;
                }
                front.stop().await
            })
        })
        .await
        .unwrap();
        assert!(result.is_err() && stop.certain && stop.free);
        assert!(front.close().await.certain && f.gone());
        assert_eq!(
            f.events(),
            "background\ncall\nstop\nrelease\nfront\ncall\nstop\nrelease\n"
        );
    }

    #[tokio::test]
    async fn unrelated_reply_does_not_confirm_stop_and_timeout_reaps_only_our_child() {
        let f = Fixture::new();
        let other = Fixture::new();
        let live = other.start(false).await;
        fs::write(f.0.path().join("silent"), "").unwrap();
        let session = f.start(true).await;
        let start = Instant::now();
        let stopped = timeout(Duration::from_secs(3), session.stop())
            .await
            .unwrap();
        assert!(!stopped.certain && !stopped.free);
        assert!(start.elapsed() >= Duration::from_secs(1));
        assert!(f.gone());
        assert!(!session.close().await.free);
        assert!(!other.gone());
        assert!(live.close().await.certain);
    }

    #[tokio::test]
    async fn an_unconfirmed_background_stop_reports_uncertainty() {
        let f = Fixture::new();
        fs::write(f.0.path().join("refused"), "").unwrap();
        let stopped = f.start(false).await.close().await;
        assert!(!stopped.certain && !stopped.free && stopped.warning().is_some());
        assert!(f.gone());
    }

    #[tokio::test]
    async fn negative_acknowledgement_is_uncertain() {
        let f = Fixture::new();
        fs::write(f.0.path().join("refused"), "").unwrap();
        assert!(!f.start(true).await.close().await.certain);
        assert!(f.gone());
        assert_eq!(f.events(), "front\nstop\nrelease\n");
    }

    #[tokio::test]
    async fn drop_stops_and_reaps_even_if_the_child_ignores_eof() {
        let f = Fixture::new();
        drop(f.start(false).await);
        timeout(Duration::from_secs(3), async {
            while !f.gone() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.events(), "background\nstop\nrelease\n");
    }
}

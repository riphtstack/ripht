//! php -S's router: it runs first for every request, and `return false`
//! declines the request. A declined request runs its PHP target in the same
//! request, or reports the decline for a host to serve the file itself.
//!
//! Its own binary: the engine starts once per process.

use std::path::Path;

use tempfile::TempDir;

use ripht_php_sapi::{
    AbortReason, Engine, ExecutionResult, ResponseHeader, ResponseSink,
    ScriptRouter, SinkResult, WebRequest,
};

struct DeclineRecorder {
    declined: std::rc::Rc<std::cell::Cell<bool>>,
}

impl ResponseSink for DeclineRecorder {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        SinkResult::Continue
    }
    fn write(&mut self, _bytes: &[u8]) -> SinkResult {
        SinkResult::Continue
    }
    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }
    fn finish(&mut self) -> SinkResult {
        SinkResult::Continue
    }
    fn abort(&mut self, _reason: AbortReason) {}
    fn decline(&mut self) {
        self.declined.set(true);
    }
}

fn fixture() -> TempDir {
    let directory = tempfile::Builder::new()
        .prefix("ripht-script-router-")
        .tempdir()
        .unwrap();
    std::fs::write(
        directory
            .path()
            .join("router.php"),
        r#"<?php
$uri = $_SERVER['REQUEST_URI'];
if ($uri === '/declines') { return false; }
if ($uri === '/zero') { return 0; }
if ($uri === '/null') { return null; }
if ($uri === '/exits') { echo 'left'; exit(0); }
if ($uri === '/state') { $GLOBALS['from_router'] = 'kept'; return false; }
if ($uri === '/destructor') {
    return new class {
        public function __destruct() { throw new Exception('from the destructor'); }
    };
}
echo 'router:', $uri;
"#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("target.php"),
        "<?php echo 'target:', $GLOBALS['from_router'] ?? '-', ':', basename($_SERVER['SCRIPT_FILENAME']);",
    )
    .unwrap();
    directory
}

fn routed(
    directory: &Path,
    uri: &str,
    runs_script_on_decline: bool,
) -> ExecutionResult {
    let mut context = WebRequest::get()
        .uri(uri)
        .build(directory.join("target.php"))
        .expect("the target exists");
    context.router = Some(ScriptRouter {
        script: directory.join("router.php"),
        runs_script_on_decline,
    });
    Engine::execute(context).expect("the request runs")
}

#[test]
fn a_router_handles_or_declines_each_request() {
    Engine::start().expect("the engine starts");
    let fixture = fixture();
    let directory = fixture.path();

    for (uri, runs_script_on_decline, body, declined) in [
        ("/page", true, "router:/page", false),
        ("/declines", true, "target:-:target.php", true),
        ("/state", true, "target:kept:target.php", true),
        ("/declines", false, "", true),
        ("/zero", true, "", false),
        ("/null", true, "", false),
        ("/exits", true, "left", false),
    ] {
        let result = routed(directory, uri, runs_script_on_decline);
        assert_eq!(result.text(), body, "{uri} {runs_script_on_decline}");
        assert_eq!(
            result.is_router_declined(),
            declined,
            "{uri} {runs_script_on_decline}"
        );
    }

    // A streaming request reports the decline too, and streams the target.
    let mut context = WebRequest::get()
        .uri("/declines")
        .build(directory.join("target.php"))
        .unwrap();
    context.router = Some(ScriptRouter {
        script: directory.join("router.php"),
        runs_script_on_decline: true,
    });
    let streamed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = std::rc::Rc::clone(&streamed);
    let result = Engine::execute_streaming(context, move |chunk| {
        sink.borrow_mut()
            .extend_from_slice(chunk);
    })
    .unwrap();
    assert!(result.is_router_declined());
    assert_eq!(streamed.borrow().as_slice(), b"target:-:target.php");

    // A host sink hears of a decline that leaves the request to it.
    for (uri, runs_script_on_decline, declined) in [
        ("/declines", false, true),
        ("/declines", true, false),
        ("/page", false, false),
    ] {
        let mut context = WebRequest::get()
            .uri(uri)
            .build(directory.join("target.php"))
            .unwrap();
        context.router = Some(ScriptRouter {
            script: directory.join("router.php"),
            runs_script_on_decline,
        });
        let heard = std::rc::Rc::new(std::cell::Cell::new(false));
        Engine::execute_with_sink(
            context,
            DeclineRecorder {
                declined: std::rc::Rc::clone(&heard),
            },
        )
        .unwrap();
        assert_eq!(heard.get(), declined, "{uri} {runs_script_on_decline}");
    }

    // Without a router the target runs and nothing declines.
    let plain = Engine::execute(
        WebRequest::get()
            .uri("/declines")
            .build(directory.join("target.php"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(plain.text(), "target:-:target.php");
    assert!(!plain.is_router_declined());
}

#[test]
fn a_router_result_whose_destructor_throws_fails_only_its_request() {
    Engine::start().expect("the engine starts");
    let fixture = fixture();

    let failed = routed(fixture.path(), "/destructor", true);
    let next = routed(fixture.path(), "/page", true);

    assert_eq!(failed.status(), 500);
    assert!(
        failed
            .text()
            .contains("Uncaught Exception: from the destructor"),
        "{}",
        failed.text()
    );
    assert!(!failed.is_router_declined());
    assert_eq!(next.text(), "router:/page");
}

#[cfg(windows)]
#[test]
fn scripts_named_by_verbatim_paths_run() {
    Engine::start().expect("the engine starts");
    let fixture = fixture();
    let verbatim = fixture
        .path()
        .canonicalize()
        .unwrap();
    assert!(
        verbatim
            .as_os_str()
            .to_string_lossy()
            .starts_with(r"\\?\")
    );

    let script = WebRequest::get()
        .build(verbatim.join("target.php"))
        .unwrap();
    let script = Engine::execute(script).expect("the request runs");
    let routed = routed(&verbatim, "/page", true);

    assert_eq!(script.text(), "target:-:target.php");
    assert_eq!(routed.text(), "router:/page");
}

//! php -S's router: it runs first for every request, and `return false`
//! declines the request. A declined request runs its PHP target in the same
//! request, or reports the decline for a host to serve the file itself.
//!
//! Its own binary: the engine starts once per process.

use std::path::{Path, PathBuf};

use ripht_php_sapi::{
    AbortReason, ExecutionResult, ResponseHeader, ResponseSink, RiphtSapi,
    ScriptRouter, SinkResult, WebRequest,
};

struct DeclineRecorder {
    declined: std::rc::Rc<std::cell::Cell<bool>>,
    finished: bool,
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
        self.finished = true;
        SinkResult::Continue
    }
    fn abort(&mut self, _reason: AbortReason) {}
    fn is_finished(&self) -> bool {
        self.finished
    }
    fn decline(&mut self) {
        self.declined.set(true);
    }
}

fn fixture() -> PathBuf {
    let directory = std::env::temp_dir()
        .join(format!("ripht-script-router-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("router.php"),
        r#"<?php
$uri = $_SERVER['REQUEST_URI'];
if ($uri === '/declines') { return false; }
if ($uri === '/zero') { return 0; }
if ($uri === '/null') { return null; }
if ($uri === '/exits') { echo 'left'; exit(0); }
if ($uri === '/state') { $GLOBALS['from_router'] = 'kept'; return false; }
echo 'router:', $uri;
"#,
    )
    .unwrap();
    std::fs::write(
        directory.join("target.php"),
        "<?php echo 'target:', $GLOBALS['from_router'] ?? '-', ':', basename($_SERVER['SCRIPT_FILENAME']);",
    )
    .unwrap();
    directory
}

fn routed(directory: &Path, uri: &str, then_script: bool) -> ExecutionResult {
    let mut context = WebRequest::get()
        .with_uri(uri)
        .build(directory.join("target.php"))
        .expect("the target exists");
    context.router = Some(ScriptRouter {
        script: directory.join("router.php"),
        then_script,
    });
    RiphtSapi::execute(context).expect("the request runs")
}

#[test]
fn a_router_handles_or_declines_each_request() {
    RiphtSapi::start().expect("the engine starts");
    let directory = fixture();

    for (uri, then_script, body, declined) in [
        ("/page", true, "router:/page", false),
        ("/declines", true, "target:-:target.php", true),
        ("/state", true, "target:kept:target.php", true),
        ("/declines", false, "", true),
        ("/zero", true, "", false),
        ("/null", true, "", false),
        ("/exits", true, "left", false),
    ] {
        let result = routed(&directory, uri, then_script);
        assert_eq!(result.body_string(), body, "{uri} {then_script}");
        assert_eq!(result.router_declined(), declined, "{uri} {then_script}");
    }

    // A streaming request reports the decline too, and streams the target.
    let mut context = WebRequest::get()
        .with_uri("/declines")
        .build(directory.join("target.php"))
        .unwrap();
    context.router = Some(ScriptRouter {
        script: directory.join("router.php"),
        then_script: true,
    });
    let streamed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = std::rc::Rc::clone(&streamed);
    let result = RiphtSapi::execute_streaming(context, move |chunk| {
        sink.borrow_mut()
            .extend_from_slice(chunk);
    })
    .unwrap();
    assert!(result.router_declined());
    assert_eq!(streamed.borrow().as_slice(), b"target:-:target.php");

    // A host sink hears of a decline that leaves the request to it.
    for (uri, then_script, declined) in [
        ("/declines", false, true),
        ("/declines", true, false),
        ("/page", false, false),
    ] {
        let mut context = WebRequest::get()
            .with_uri(uri)
            .build(directory.join("target.php"))
            .unwrap();
        context.router = Some(ScriptRouter {
            script: directory.join("router.php"),
            then_script,
        });
        let heard = std::rc::Rc::new(std::cell::Cell::new(false));
        RiphtSapi::execute_with_sink(
            context,
            DeclineRecorder {
                declined: std::rc::Rc::clone(&heard),
                finished: false,
            },
        )
        .unwrap();
        assert_eq!(heard.get(), declined, "{uri} {then_script}");
    }

    // Without a router the target runs and nothing declines.
    let plain = RiphtSapi::execute(
        WebRequest::get()
            .with_uri("/declines")
            .build(directory.join("target.php"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(plain.body_string(), "target:-:target.php");
    assert!(!plain.router_declined());
    let _ = std::fs::remove_dir_all(&directory);
}

use super::env::scripts_dir;
use super::protocol::{Method, Request, Response, read_message, write_message};
use ripht_php_sapi::{Engine, WebRequest};
use serde_bytes::ByteBuf;
use std::io::{self, BufReader, BufWriter};

pub fn maybe_run_worker() {
    if std::env::var("SAPI_WORKER").is_ok() {
        run_worker_loop();
        std::process::exit(0);
    }
}

fn run_worker_loop() {
    Engine::start().expect("start PHP engine");

    let stdin = io::stdin().lock();
    let stdout = io::stdout().lock();

    let mut reader = BufReader::new(stdin);
    let mut writer = BufWriter::new(stdout);

    loop {
        let req: Request = match read_message(&mut reader) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => {
                let resp = Response::Error {
                    message: format!("Failed to read request: {}", e),
                };
                let _ = write_message(&mut writer, &resp);
                continue;
            }
        };

        let resp = handle_request(req);

        if let Err(e) = write_message(&mut writer, &resp) {
            eprintln!("Worker: failed to write response: {}", e);
            break;
        }
    }
}

fn handle_request(req: Request) -> Response {
    match req {
        Request::Exec {
            method,
            script,
            uri,
            content_type,
            body,
        } => execute_php(&script, method, uri, content_type, body),

        Request::Echo { size } => Response::Echo { size },

        Request::Shutdown => {
            std::process::exit(0);
        }
    }
}

fn execute_php(
    script: &str,
    method: Method,
    uri: Option<String>,
    content_type: Option<String>,
    body: Option<ByteBuf>,
) -> Response {
    let script_path = scripts_dir().join(script);

    if !script_path.exists() {
        return Response::Error {
            message: format!("Script not found: {}", script_path.display()),
        };
    }

    let mut builder = match method {
        Method::Get => WebRequest::get(),
        Method::Post => WebRequest::post(),
        Method::Put => WebRequest::put(),
        Method::Delete => WebRequest::delete(),
        Method::Patch => WebRequest::patch(),
        Method::Head => WebRequest::head(),
        Method::Options => WebRequest::options(),
    };

    if let Some(ref u) = uri {
        builder = builder.uri(u);
    }

    if let Some(ref ct) = content_type {
        builder = builder.content_type(ct);
    }

    if let Some(ref b) = body {
        builder = builder.body(b.to_vec());
        if content_type.is_none() {
            builder = builder.content_type("application/octet-stream");
        }
    }

    let ctx = match builder.build(&script_path) {
        Ok(c) => c,
        Err(e) => {
            return Response::Error {
                message: format!("Failed to build context: {}", e),
            };
        }
    };

    match Engine::execute(ctx) {
        Ok(result) => Response::Exec {
            status: result.status(),
            body: result.into_body(),
        },
        Err(e) => Response::Error {
            message: format!("Execution failed: {}", e),
        },
    }
}

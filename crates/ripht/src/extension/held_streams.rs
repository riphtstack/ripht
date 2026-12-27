//! Native PHP publishing (`Ripht\Stream\Native\publish`) for held SSE streams.
//!
//! When a linked server enables [`HeldStreams`](crate::HeldStreams), Ripht
//! automatically adds [`HeldStreamsExtension`] to its worker extension set so
//! PHP scripts can publish messages to any open channel held by the server.

use std::ffi::c_void;

use ripht_host::STREAM_PUBLISH_CALL;
use ripht_php_sapi::native::{
    self, ArgInfo, Call, Function, NativeType, PhpResult, PhpValue, ReturnValue, ZvalRef,
};
use ripht_php_worker::{DEFAULT_HOST_CALL_TIMEOUT, HostCallFailure, HostCallResult, HostPort};

use super::descriptor::{Capability, ExtensionDescriptor, ExtensionName, ExtensionVersion};
use super::error::ExtensionError;
use super::host_call::failure;
use super::host_control::call_timeout;
use super::set::{EngineExtension, ExtensionRegistry};

/// Registers `Ripht\Stream\Native\publish`, letting PHP scripts publish SSE
/// messages to channels held by the server.
///
/// ```php
/// Ripht\Stream\Native\publish(
///     string $channel,
///     string $data,
///     ?string $event = null,
///     ?string $id = null,
/// ): int
/// ```
///
/// Returns how many open streams received the message (`0` if nobody is
/// listening on `$channel`, in which case the message is discarded). Invalid
/// channel names, oversized messages, or a full server buffer throw
/// `\RuntimeException` with a message starting with `handler_failed: ...`.
/// Calling `publish` outside a served HTTP worker (such as a CLI command)
/// throws `\RuntimeException` with code `13` (`no_port`).
///
/// [`AppServer::held_streams`](crate::AppServer::held_streams) and
/// [`AppPool::held_streams`](crate::AppPool::held_streams) register this
/// extension automatically on linked workers. Add it manually to an
/// [`ExtensionSet`](super::ExtensionSet) only if you need the function defined
/// in a custom or CLI engine process. Named `held-streams` (version `1.0.0`),
/// declaring [`Capability::HostCall`](super::Capability::HostCall).
#[derive(Clone, Copy, Debug, Default)]
pub struct HeldStreamsExtension;

impl EngineExtension for HeldStreamsExtension {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("held-streams").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::HostCall)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.ripht_natives(&NATIVES)
    }
}

/// `string $channel, string $data, ?string $event = null, ?string $id = null): int`.
static ARGINFO: [ArgInfo; 5] = [
    ArgInfo::return_type(NativeType::Int, 2),
    ArgInfo::required(c"channel".as_ptr(), NativeType::String),
    ArgInfo::required(c"data".as_ptr(), NativeType::String),
    ArgInfo::default_null(c"event".as_ptr(), NativeType::String),
    ArgInfo::default_null(c"id".as_ptr(), NativeType::String),
];

static NATIVES: [Function; 1] = [
    // SAFETY: the name and arginfo point to immutable static data, the arginfo
    // has one return row and four parameter rows, and the handler uses PHP's
    // native function calling convention.
    unsafe {
        Function::new_unchecked(
            c"Ripht\\Stream\\Native\\publish".as_ptr(),
            zif_publish,
            ARGINFO.as_ptr().cast(),
            4,
        )
    },
];

unsafe extern "C" fn zif_publish(execute_data: *mut c_void, return_value: *mut ReturnValue) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke_throwing` validates them, contains Rust panics, and throws the
    // handler's error.
    let _ = unsafe { native::invoke_throwing(execute_data, return_value, publish) };
}

/// Publishes through the host and returns how many streams the message
/// reached, or throws why it reached none.
fn publish(call: &Call<'_>) -> PhpResult<PhpValue> {
    let channel = call.typed_arg(1, ZvalRef::bytes)?;
    let data = call.typed_arg(2, ZvalRef::bytes)?;
    let event = optional_text(call, 3)?;
    let id = optional_text(call, 4)?;
    let Some(port) = call.request_state::<HostPort>() else {
        return Err(failure(
            HostCallFailure::NoPort,
            "this request runs without a host, so it has no streams to publish to",
        ));
    };
    let Some(timeout) = call_timeout(DEFAULT_HOST_CALL_TIMEOUT, call.execution_time_remaining())
    else {
        return Err(failure(
            HostCallFailure::ExecutionTime,
            "too little max_execution_time is left to wait for the host",
        ));
    };
    let payload = ripht_host::encode_publish(channel, data, event, id);

    match port.call(STREAM_PUBLISH_CALL, &payload, timeout) {
        HostCallResult::Ok { payload } => {
            let count = payload.try_into().map(u64::from_le_bytes).map_err(|_| {
                failure(
                    HostCallFailure::HandlerFailed,
                    "the host's reply is malformed",
                )
            })?;

            Ok(PhpValue::Int(i64::try_from(count).unwrap_or(i64::MAX)))
        }
        HostCallResult::Failed { reason, message } => Err(failure(reason, &message)),
    }
}

/// Argument `n`'s bytes, or `None` when it was skipped or passed `null`.
fn optional_text<'call>(call: &'call Call<'_>, n: usize) -> PhpResult<Option<&'call [u8]>> {
    if call.num_args() < n as u32 || call.arg_value(n)?.is_null() {
        return Ok(None);
    }

    Ok(Some(call.typed_arg(n, ZvalRef::bytes)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PHP keeps this entry: four parameter rows under the namespaced name.
    #[test]
    fn the_native_declares_four_parameters_under_its_namespace() {
        assert_eq!(NATIVES[0].required_num_args(), 4);
        assert_eq!(
            NATIVES[0].name().map(|name| name.to_bytes()),
            Some(&b"Ripht\\Stream\\Native\\publish"[..])
        );
    }
}

//! Private host view of the worker-owned PHP request frame.

use crate::DynamicRequest;

pub use ripht_php_worker::request::{ConnectionMetadata, PhpRequestFrameError};
pub use ripht_php_worker::request::{PhpRequestFrame, PhpRequestParts};

impl TryFrom<DynamicRequest> for PhpRequestFrame {
    type Error = PhpRequestFrameError;

    fn try_from(request: DynamicRequest) -> Result<Self, Self::Error> {
        let DynamicRequest {
            plan,
            method,
            version,
            authority,
            target_scheme,
            connection,
            headers,
            body,
            ..
        } = request;
        let crate::PhpPlan {
            script_filename,
            script_name,
            path_info,
            document_root,
            request_uri,
            query_string,
        } = plan;
        let script_filename = script_filename
            .unstrict()
            .into_os_string()
            .into_string()
            .map_err(|_| PhpRequestFrameError::NonUtf8ScriptFilename)?;
        let document_root = document_root
            .into_strictpath()
            .map_err(|_| PhpRequestFrameError::InvalidDocumentRootBoundary)?
            .unstrict()
            .into_os_string()
            .into_string()
            .map_err(|_| PhpRequestFrameError::NonUtf8DocumentRoot)?;

        PhpRequestFrame::from_http_parts(PhpRequestParts {
            method,
            version,
            request_uri,
            query_string,
            headers: &headers,
            body: &body,
            script_filename,
            script_name,
            path_info,
            document_root,
            authority: authority.map(|value| value.to_string()),
            target_scheme: target_scheme.map(|value| value.to_string()),
            connection,
        })
    }
}

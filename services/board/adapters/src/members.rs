//! Member checks against user over gRPC.

use std::time::Duration;

use blueprint_proto::user::v1::GetMemberRequest;
use blueprint_proto::user::v1::member_directory_client::MemberDirectoryClient;
use board_application::{AppError, MemberDirectory};
use tonic::metadata::{MetadataKey, MetadataValue};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

type Traced = InterceptedService<Channel, fn(Request<()>) -> Result<Request<()>, Status>>;

/// tonic client. `Channel` is cheap to clone and multiplexes requests over
/// one HTTP/2 connection.
#[derive(Clone)]
pub struct GrpcMemberDirectory {
    client: MemberDirectoryClient<Traced>,
}

/// Adds the W3C `traceparent` of the current span to the call, so user's
/// span joins board's trace.
fn propagate(mut req: Request<()>) -> Result<Request<()>, Status> {
    for (k, v) in blueprint_core::telemetry::propagation::current_fields() {
        if let (Ok(k), Ok(v)) = (
            MetadataKey::from_bytes(k.as_bytes()),
            MetadataValue::try_from(v.as_str()),
        ) {
            req.metadata_mut().insert(k, v);
        }
    }
    Ok(req)
}

impl GrpcMemberDirectory {
    /// Connects on first use, so board starts even while user is down.
    pub fn connect_lazy(url: &str) -> anyhow::Result<Self> {
        let channel = Endpoint::from_shared(url.to_string())?
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(5))
            .connect_lazy();
        Ok(Self {
            client: MemberDirectoryClient::with_interceptor(channel, propagate as _),
        })
    }
}

impl MemberDirectory for GrpcMemberDirectory {
    #[tracing::instrument(name = "grpc MemberDirectory/GetMember", skip_all)]
    async fn is_active(&self, user_id: &str) -> Result<bool, AppError> {
        let res = self
            .client
            .clone()
            .get_member(GetMemberRequest {
                user_id: user_id.to_string(),
            })
            .await;
        match res {
            Ok(_) => Ok(true),
            Err(s) if s.code() == Code::NotFound => Ok(false),
            Err(s) => Err(AppError::Unavailable(format!(
                "user gRPC {:?}: {}",
                s.code(),
                s.message()
            ))),
        }
    }
}

/// Test doubles.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Every id except "withdrawn" is an active member.
    pub struct Members;

    impl MemberDirectory for Members {
        async fn is_active(&self, user_id: &str) -> Result<bool, AppError> {
            Ok(user_id != "withdrawn")
        }
    }
}

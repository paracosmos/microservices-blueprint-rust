//! Member checks against user over gRPC.

use std::time::Duration;

use blueprint_proto::user::v1::GetMemberRequest;
use blueprint_proto::user::v1::member_directory_client::MemberDirectoryClient;
use board_application::{AppError, MemberDirectory};
use tonic::Code;
use tonic::transport::{Channel, Endpoint};

/// tonic client. `Channel` is cheap to clone and multiplexes requests over
/// one HTTP/2 connection.
#[derive(Clone)]
pub struct GrpcMemberDirectory {
    client: MemberDirectoryClient<Channel>,
}

impl GrpcMemberDirectory {
    /// Connects on first use, so board starts even while user is down.
    pub fn connect_lazy(url: &str) -> anyhow::Result<Self> {
        let channel = Endpoint::from_shared(url.to_string())?
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(5))
            .connect_lazy();
        Ok(Self {
            client: MemberDirectoryClient::new(channel),
        })
    }
}

impl MemberDirectory for GrpcMemberDirectory {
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

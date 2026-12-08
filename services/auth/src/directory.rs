//! Credential checks against user.

use std::future::Future;

use blueprint_proto::user::v1::SignInLocalRequest;
use blueprint_proto::user::v1::user_auth_service_client::UserAuthServiceClient;
use tonic::Code;
use tonic::transport::{Channel, Endpoint};

#[derive(Debug, Clone)]
pub struct Identity {
    pub user_id: String,
}

#[derive(Debug, thiserror::Error)]
pub enum DirectoryError {
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("user service unavailable: {0}")]
    Unavailable(String),
}

pub trait UserDirectory: Send + Sync + 'static {
    fn sign_in_local(
        &self,
        email: &str,
        password: &str,
    ) -> impl Future<Output = Result<Identity, DirectoryError>> + Send;
}

/// tonic client. `Channel` is cheap to clone and multiplexes requests over
/// one HTTP/2 connection.
#[derive(Clone)]
pub struct GrpcUserDirectory {
    client: UserAuthServiceClient<Channel>,
}

impl GrpcUserDirectory {
    pub fn connect_lazy(url: &str) -> anyhow::Result<Self> {
        let channel = Endpoint::from_shared(url.to_string())?
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(10))
            .connect_lazy();
        Ok(Self {
            client: UserAuthServiceClient::new(channel),
        })
    }
}

impl UserDirectory for GrpcUserDirectory {
    async fn sign_in_local(&self, email: &str, password: &str) -> Result<Identity, DirectoryError> {
        let mut client = self.client.clone();
        let res = client
            .sign_in_local(SignInLocalRequest {
                email: email.to_string(),
                password: password.to_string(),
            })
            .await;
        match res {
            Ok(reply) => Ok(Identity {
                user_id: reply.into_inner().user_id,
            }),
            Err(s) if matches!(s.code(), Code::Unauthenticated | Code::InvalidArgument) => {
                Err(DirectoryError::InvalidCredentials)
            }
            Err(s) => Err(DirectoryError::Unavailable(format!(
                "{:?}: {}",
                s.code(),
                s.message()
            ))),
        }
    }
}

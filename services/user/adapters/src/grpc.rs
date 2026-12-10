//! gRPC server for board: member lookups. Internal only.

use std::sync::Arc;

use blueprint_proto::user::v1::member_directory_server::{MemberDirectory, MemberDirectoryServer};
use blueprint_proto::user::v1::{GetMemberRequest, Member};
use tonic::{Request, Response, Status};
use user_application::{AppError, ConsentError, PasswordHasher, UserRepository, UserService};

pub struct MemberDirectoryGrpc<R, H> {
    users: Arc<UserService<R, H>>,
}

impl<R: UserRepository, H: PasswordHasher> MemberDirectoryGrpc<R, H> {
    pub fn server(users: Arc<UserService<R, H>>) -> MemberDirectoryServer<Self> {
        MemberDirectoryServer::new(Self { users })
    }
}

fn status(e: AppError) -> Status {
    match e {
        AppError::NotFound => Status::not_found("member not found"),
        AppError::NoPassword => Status::failed_precondition("the account has no password"),
        AppError::Invalid(d) => Status::invalid_argument(d.to_string()),
        AppError::Consent(c @ ConsentError::RequiredWithdrawal) => {
            Status::failed_precondition(c.to_string())
        }
        // ABORTED: a concurrency conflict the client may retry (gRPC status code guide).
        AppError::Consent(c @ ConsentError::Concurrent) => Status::aborted(c.to_string()),
        AppError::Consent(c) => Status::invalid_argument(c.to_string()),
        AppError::InvalidQuery(m) => Status::invalid_argument(m),
        AppError::InvalidRecovery => Status::invalid_argument("invalid recovery request"),
        AppError::InvalidCredentials => Status::unauthenticated("invalid credentials"),
        AppError::EmailTaken => Status::already_exists("email already registered"),
        AppError::Infra(msg) => {
            tracing::error!(error = %msg, "gRPC internal error");
            Status::internal("internal error")
        }
    }
}

#[tonic::async_trait]
impl<R: UserRepository, H: PasswordHasher> MemberDirectory for MemberDirectoryGrpc<R, H> {
    async fn get_member(&self, req: Request<GetMemberRequest>) -> Result<Response<Member>, Status> {
        let user = self
            .users
            .me(&req.into_inner().user_id)
            .await
            .map_err(status)?;
        Ok(Response::new(Member {
            user_id: user.id,
            nickname: user.nickname.as_str().to_string(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing};
    use user_application::SignUpConsents;

    #[tokio::test]
    async fn returns_active_members_only() {
        let users = Arc::new(UserService::new(
            SeaOrmUserRepository::new(testing::sqlite().await),
            Argon2Hasher,
        ));
        let kim = users
            .sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim",
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let grpc = MemberDirectoryGrpc {
            users: users.clone(),
        };
        let ask = |id: &str| {
            Request::new(GetMemberRequest {
                user_id: id.to_string(),
            })
        };

        let found = grpc.get_member(ask(&kim.id)).await.unwrap().into_inner();
        assert_eq!(found.nickname, "kim");

        users.withdraw(&kim.id).await.unwrap();
        let gone = grpc.get_member(ask(&kim.id)).await.unwrap_err();
        assert_eq!(gone.code(), tonic::Code::NotFound);
        let unknown = grpc.get_member(ask("nobody")).await.unwrap_err();
        assert_eq!(unknown.code(), tonic::Code::NotFound);
    }
}

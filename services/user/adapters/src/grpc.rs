//! gRPC server for auth: credential checks. Internal only.

use std::sync::Arc;

use blueprint_proto::user::v1::user_auth_service_server::{UserAuthService, UserAuthServiceServer};
use blueprint_proto::user::v1::{
    OAuthProvider as ProtoProvider, SignInLocalRequest, SignInOAuthRequest, SignInReply,
};
use tonic::{Request, Response, Status};
use user_application::{AppError, PasswordHasher, UserRepository, UserService};
use user_domain::User;

pub struct UserAuthGrpc<R, H> {
    users: Arc<UserService<R, H>>,
}

impl<R: UserRepository, H: PasswordHasher> UserAuthGrpc<R, H> {
    pub fn server(users: Arc<UserService<R, H>>) -> UserAuthServiceServer<Self> {
        UserAuthServiceServer::new(Self { users })
    }
}

fn reply(u: User) -> Response<SignInReply> {
    Response::new(SignInReply {
        user_id: u.id,
        email: u.email.map(|e| e.as_str().to_string()).unwrap_or_default(),
    })
}

fn status(e: AppError) -> Status {
    match e {
        AppError::InvalidCredentials => Status::unauthenticated("invalid credentials"),
        AppError::Invalid(d) => Status::invalid_argument(d.to_string()),
        AppError::NotFound => Status::not_found("not found"),
        AppError::EmailTaken => Status::already_exists("email already registered"),
        AppError::Infra(msg) => {
            tracing::error!(error = %msg, "gRPC internal error");
            Status::internal("internal error")
        }
    }
}

#[tonic::async_trait]
impl<R: UserRepository, H: PasswordHasher> UserAuthService for UserAuthGrpc<R, H> {
    async fn sign_in_local(
        &self,
        req: Request<SignInLocalRequest>,
    ) -> Result<Response<SignInReply>, Status> {
        let req = req.into_inner();
        self.users
            .sign_in_local(&req.email, &req.password)
            .await
            .map(reply)
            .map_err(status)
    }

    async fn sign_in_o_auth(
        &self,
        req: Request<SignInOAuthRequest>,
    ) -> Result<Response<SignInReply>, Status> {
        let req = req.into_inner();
        let provider = match req.provider() {
            ProtoProvider::Google => "GOOGLE",
            ProtoProvider::Apple => "APPLE",
            ProtoProvider::Unspecified => {
                return Err(Status::invalid_argument("provider is required"));
            }
        };
        self.users
            .sign_in_oauth(
                provider,
                &req.provider_uid,
                &req.email,
                req.provider_name.as_deref(),
            )
            .await
            .map(reply)
            .map_err(status)
    }
}

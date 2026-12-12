//! Authentication types
//!
//! This module contains all authentication-related types and structures.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// User structure
#[derive(Serialize, Deserialize, Clone, sqlx::FromRow)]
pub struct User {
    pub id: String,
    pub username: String,
    #[serde(skip_serializing)]
    pub password_hash: String,
    pub role: String, // admin, user
    #[serde(skip_serializing)]
    pub session_version: i64,
}

impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for LoginResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginResponse")
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// JWT claims structure
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: String,      // subject (user id)
    pub username: String, // username
    pub role: String,     // user role
    pub exp: i64,         // expiration time
    pub iat: usize,       // issued at time
    pub session_version: i64,
}

impl Claims {
    /// Administrative access is decided only by the stored role.
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

/// Login request structure
#[derive(Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

/// Login response structure
#[derive(Serialize, Deserialize, Clone)]
pub struct LoginResponse {
    pub token: String,
    pub user: UserResponse,
}

/// User response structure (without sensitive data)
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct UserResponse {
    pub id: String,
    pub username: String,
    pub role: String,
}

/// Authentication error structure
#[derive(Debug, Error, Serialize, Deserialize)]
#[error("{message}")]
pub struct AuthError {
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_records_keep_secrets_out_of_diagnostics_and_user_json() {
        let user = User {
            id: "id".into(),
            username: "name".into(),
            password_hash: "synthetic-hash".into(),
            role: "user".into(),
            session_version: 1,
        };
        assert!(!serde_json::to_value(&user)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("password_hash"));
        assert!(!format!("{user:?}").contains("synthetic-hash"));
        let login = LoginResponse {
            token: "synthetic-token".into(),
            user: UserResponse {
                id: user.id,
                username: user.username,
                role: user.role,
            },
        };
        assert!(!format!("{login:?}").contains("synthetic-token"));
        assert_eq!(
            serde_json::to_value(login).unwrap()["token"],
            "synthetic-token"
        );
    }
}

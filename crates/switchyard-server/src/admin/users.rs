// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Local admin user file: Argon2id hashes, bootstrap account, create/delete.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use serde::{Deserialize, Serialize};

use crate::{ServerError, ServerResult};

pub(crate) const BOOTSTRAP_USERNAME: &str = "admin";
pub(crate) const BOOTSTRAP_PASSWORD: &str = "password123";
const USERS_VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct UserRecord {
    pub username: String,
    pub password_hash: String,
    pub must_change_password: bool,
    pub auth_source: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct UserFile {
    version: u32,
    users: Vec<UserRecord>,
}

#[derive(Clone)]
pub(crate) struct UserStore {
    path: PathBuf,
    users: Vec<UserRecord>,
}

impl UserStore {
    /// Loads the file, or creates the bootstrap `admin` account when it is missing.
    pub(crate) fn load_or_bootstrap(path: PathBuf) -> ServerResult<Self> {
        if path.exists() {
            Self::load(path)
        } else {
            let store = Self {
                path,
                users: vec![UserRecord {
                    username: BOOTSTRAP_USERNAME.to_string(),
                    password_hash: hash_password(BOOTSTRAP_PASSWORD)?,
                    must_change_password: true,
                    auth_source: "local".to_string(),
                }],
            };
            store.persist()?;
            Ok(store)
        }
    }

    fn load(path: PathBuf) -> ServerResult<Self> {
        let raw = fs::read_to_string(&path).map_err(|error| {
            ServerError::new(format!(
                "failed to read admin users {}: {error}",
                path.display()
            ))
        })?;
        let file: UserFile = serde_json::from_str(&raw).map_err(|error| {
            ServerError::new(format!(
                "failed to parse admin users {}: {error}",
                path.display()
            ))
        })?;
        if file.version != USERS_VERSION {
            return Err(ServerError::new(format!(
                "unsupported admin users version {}; expected {USERS_VERSION}",
                file.version
            )));
        }
        for user in &file.users {
            if user.auth_source != "local" {
                return Err(ServerError::new(format!(
                    "unsupported auth_source {} for user {}",
                    user.auth_source, user.username
                )));
            }
            validate_username(&user.username)?;
        }
        Ok(Self {
            path,
            users: file.users,
        })
    }

    pub(crate) fn list(&self) -> impl Iterator<Item = &UserRecord> {
        self.users.iter()
    }

    pub(crate) fn get(&self, username: &str) -> Option<&UserRecord> {
        self.users.iter().find(|user| user.username == username)
    }

    pub(crate) fn authenticate(&self, username: &str, password: &str) -> Option<&UserRecord> {
        let user = self.get(username)?;
        verify_password(password, &user.password_hash).then_some(user)
    }

    pub(crate) fn set_password(
        &mut self,
        username: &str,
        current: &str,
        new_password: &str,
    ) -> ServerResult<()> {
        validate_new_password(new_password)?;
        let Some(index) = self.users.iter().position(|user| user.username == username) else {
            return Err(ServerError::new("user not found"));
        };
        if !verify_password(current, &self.users[index].password_hash) {
            return Err(ServerError::new("invalid credentials"));
        }
        self.users[index].password_hash = hash_password(new_password)?;
        self.users[index].must_change_password = false;
        self.persist()
    }

    pub(crate) fn create(&mut self, username: String, password: &str) -> ServerResult<()> {
        validate_username(&username)?;
        validate_new_password(password)?;
        if self.get(&username).is_some() {
            return Err(ServerError::new("username already exists"));
        }
        self.users.push(UserRecord {
            username,
            password_hash: hash_password(password)?,
            must_change_password: false,
            auth_source: "local".to_string(),
        });
        self.persist()
    }

    pub(crate) fn delete(&mut self, username: &str, actor: &str) -> ServerResult<()> {
        if username == actor {
            return Err(ServerError::new("cannot delete your own account"));
        }
        if self.users.len() <= 1 {
            return Err(ServerError::new("cannot delete the last user"));
        }
        let before = self.users.len();
        self.users.retain(|user| user.username != username);
        if self.users.len() == before {
            return Err(ServerError::new("user not found"));
        }
        self.persist()
    }

    fn persist(&self) -> ServerResult<()> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|error| {
                ServerError::new(format!(
                    "failed to create admin users directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let body = serde_json::to_vec_pretty(&UserFile {
            version: USERS_VERSION,
            users: self.users.clone(),
        })
        .map_err(|error| ServerError::new(format!("failed to encode admin users: {error}")))?;
        write_private_file(&self.path, &body)
    }
}

pub(crate) fn validate_username(username: &str) -> ServerResult<()> {
    if !(1..=64).contains(&username.len())
        || !username
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(ServerError::new(
            "username must be 1-64 characters of A-Z a-z 0-9 . _ -",
        ));
    }
    Ok(())
}

pub(crate) fn validate_new_password(password: &str) -> ServerResult<()> {
    if password.is_empty() {
        return Err(ServerError::new("password must not be empty"));
    }
    if password == BOOTSTRAP_PASSWORD {
        return Err(ServerError::new(
            "password must not be the bootstrap password",
        ));
    }
    Ok(())
}

fn hash_password(password: &str) -> ServerResult<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| ServerError::new(format!("failed to hash password: {error}")))
}

fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .ok()
        .and_then(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .ok()
        })
        .is_some()
}

fn write_private_file(path: &Path, body: &[u8]) -> ServerResult<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| {
        ServerError::new(format!(
            "failed to write admin users {}: {error}",
            path.display()
        ))
    })?;
    file.write_all(body)
        .and_then(|_| file.sync_all())
        .map_err(|error| {
            ServerError::new(format!(
                "failed to write admin users {}: {error}",
                path.display()
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_password_may_be_shorter_than_twelve_characters() {
        assert!(validate_new_password("short").is_ok());
    }

    #[test]
    fn new_password_rejects_empty_and_bootstrap() {
        assert!(validate_new_password("").is_err());
        assert!(validate_new_password(BOOTSTRAP_PASSWORD).is_err());
    }
}

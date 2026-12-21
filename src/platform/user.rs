use std::path::PathBuf;

use nix::unistd::{Uid, User};
use thiserror::Error;

pub fn effective_uid() -> u32 {
    Uid::effective().as_raw()
}

pub fn account_home(uid: u32) -> Result<PathBuf, UserError> {
    let user = User::from_uid(Uid::from_raw(uid))
        .map_err(|source| UserError::AccountLookup { uid, source })?
        .ok_or(UserError::AccountNotFound { uid })?;
    if !user.dir.is_absolute() {
        return Err(UserError::InvalidHome { uid });
    }
    Ok(user.dir)
}

pub fn validate_uid(uid: u32) -> Result<(), UserError> {
    if uid == 0 {
        Err(UserError::RootNotAllowed)
    } else {
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum UserError {
    #[error("running ssh-port-forwarder as root is not supported")]
    RootNotAllowed,
    #[error("cannot look up account for UID {uid}: {source}")]
    AccountLookup {
        uid: u32,
        #[source]
        source: nix::errno::Errno,
    },
    #[error("cannot find an account for UID {uid}")]
    AccountNotFound { uid: u32 },
    #[error("account for UID {uid} has no absolute home directory")]
    InvalidHome { uid: u32 },
}

#[cfg(test)]
mod tests {
    use super::validate_uid;

    #[test]
    fn root_is_rejected() {
        assert!(validate_uid(0).is_err());
    }

    #[test]
    fn normal_uid_is_allowed() {
        assert!(validate_uid(1000).is_ok());
    }
}

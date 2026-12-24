//! A synthetic dedicated profile, as the official login leaves it, with tokens made when the
//! test runs, and the service's answers for it. Shared by the live-launch tests (`#[path]`):
//! each file uses only part of it.
#![allow(dead_code)]

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use providers::provider::claude_agent_sdk::AccountId;
use serde_json::{Value, json};

use super::mock::Mock;

pub fn private_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("sdkp")
        .tempdir_in(if cfg!(target_os = "macos") {
            PathBuf::from(super::mock::SHORT_TMP)
        } else {
            std::env::temp_dir()
        })
        .unwrap()
}

pub fn private(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A dedicated profile as the official login leaves it, with tokens made now.
#[derive(Clone)]
pub struct Profile {
    pub dir: PathBuf,
    pub email: String,
    pub organization: String,
    pub account_uuid: String,
    pub organization_uuid: String,
    pub expired: bool,
    pub access: String,
    pub refresh: String,
}

pub fn unique(kind: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{kind}-{}-{nanos:x}", NEXT.fetch_add(1, Ordering::Relaxed))
}

impl Profile {
    pub fn create(root: &Path, subscription: &str, expired: bool) -> Self {
        let dir = root.join("profile");
        std::fs::create_dir_all(&dir).unwrap();
        private(&dir, 0o700);
        let profile = Self {
            dir,
            email: format!("{}@example.invalid", unique("user")),
            organization: unique("org"),
            account_uuid: unique("account-uuid"),
            organization_uuid: unique("org-uuid"),
            expired,
            access: unique("synthetic-access"),
            refresh: unique("synthetic-refresh"),
        };
        profile.write_credentials(subscription, expired);
        profile
    }

    pub fn write_credentials(&self, subscription: &str, expired: bool) {
        let expires_at: i64 = if expired { 1_000 } else { 4_102_444_800_000 };
        let credentials = json!({"claudeAiOauth": {
            "accessToken": self.access,
            "refreshToken": self.refresh,
            "expiresAt": expires_at,
            "scopes": ["user:inference", "user:profile"],
            "subscriptionType": subscription,
            "rateLimitTier": "default_claude_max_5x",
        }});
        let file = self.dir.join(".credentials.json");
        std::fs::write(&file, credentials.to_string()).unwrap();
        private(&file, 0o600);
    }

    pub fn account(&self) -> AccountId {
        AccountId::of_uuids(&self.account_uuid, &self.organization_uuid)
    }

    /// What the service answers for this credential family (`GET /api/oauth/profile`).
    pub fn service_profile(&self, extra_usage: Value) -> Value {
        json!({
            "account": {"uuid": self.account_uuid, "email": self.email, "full_name": "Synthetic", "display_name": "Synthetic", "created_at": "2024-01-01T00:00:00Z"},
            "organization": {"uuid": self.organization_uuid, "name": self.organization, "organization_type": "claude_max", "rate_limit_tier": "default_claude_max_5x", "has_extra_usage_enabled": extra_usage, "billing_type": "stripe_subscription", "subscription_created_at": "2024-01-01T00:00:00Z", "cc_onboarding_flags": {}}
        })
    }

    /// The service holds this profile, Extra Usage off.
    pub fn serve(&self, mock: &Mock) {
        mock.enable_oauth(&self.access, &self.refresh);
        if self.expired {
            mock.oauth_access_expired();
        }
        mock.oauth_profile(self.service_profile(json!(false)));
    }

    pub fn credentials(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.dir.join(".credentials.json")).unwrap()).unwrap()
    }
}

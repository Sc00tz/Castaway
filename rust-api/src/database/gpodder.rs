//! gpodder / Nextcloud sync settings.

use super::*;
use crate::services::http::{describe_error, guarded_service_client};
use crate::services::url_guard::ensure_safe_public_url_async;

/// What Nextcloud's login flow v2 hands back, reduced to the three fields the apps use.
#[derive(Debug, Clone)]
pub struct NextcloudLoginData {
    pub login_url: String,
    pub poll_token: String,
    pub poll_endpoint: String,
}

impl NextcloudLoginData {
    /// In Nextcloud's own shape (`login`, `poll.token`, `poll.endpoint`), which the apps read.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "login": self.login_url,
            "poll": { "token": self.poll_token, "endpoint": self.poll_endpoint },
        })
    }
}

/// A login flow reply is a few hundred bytes; anything bigger didn't come from that endpoint.
const NEXTCLOUD_MAX_RESPONSE: usize = 64 * 1024;

/// The address of a Nextcloud server as a user typed it: http(s), with a host, and nothing but a
/// path. A query string, fragment or credentials would let the login path be appended to a URL of
/// the caller's choosing.
pub fn nextcloud_base_url(raw: &str) -> AppResult<url::Url> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|e| AppError::bad_request(format!("Invalid Nextcloud address: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::bad_request("The Nextcloud address must start with http:// or https://"));
    }
    if parsed.host_str().is_none() {
        return Err(AppError::bad_request("The Nextcloud address has no host"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::bad_request(
            "The Nextcloud address should be just the server, e.g. https://cloud.example.com",
        ));
    }
    Ok(parsed)
}

/// Err unless `endpoint` is an http(s) URL on the same host as `base`. Nextcloud's poll endpoint
/// is always on the Nextcloud server itself; anything else is a request to make this server talk
/// to some other machine.
pub fn ensure_same_host(base: &url::Url, endpoint: &str) -> AppResult<()> {
    let parsed = url::Url::parse(endpoint).map_err(|e| AppError::bad_request(format!("Invalid poll endpoint: {e}")))?;
    let same_host = match (parsed.host_str(), base.host_str()) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    if matches!(parsed.scheme(), "http" | "https") && same_host {
        Ok(())
    } else {
        Err(AppError::bad_request("The poll endpoint must be on the Nextcloud server"))
    }
}

/// Refuse an address the server must not fetch from (private, loopback, link-local, metadata),
/// with a pointer to the setting that allows a server on the user's own network.
pub async fn ensure_fetchable(url: &url::Url) -> AppResult<()> {
    ensure_safe_public_url_async(url.as_str()).await.map_err(|reason| {
        AppError::bad_request(format!(
            "Castaway won't connect to that address ({reason}). A server on your own network has to be listed in ALLOWED_PRIVATE_NETWORKS."
        ))
    })
}

// gPodder status structure - matches Python get_user_gpodder_status response
#[derive(Debug, Clone)]
pub struct GpodderStatus {
    pub sync_type: String,
    pub gpodder_url: Option<String>,
}

impl DatabasePool {
    /// Start Nextcloud's login flow v2 at a server the user named. The address is checked against
    /// the SSRF guard first and fetched with the guarded client, so neither it nor a redirect can
    /// reach an internal service; and only the flow's own fields go back to the caller, never the
    /// body as the server returned it.
    pub async fn initiate_nextcloud_login(&self, _user_id: i32, nextcloud_url: &str) -> AppResult<NextcloudLoginData> {
        let base = nextcloud_base_url(nextcloud_url)?;
        ensure_fetchable(&base).await?;

        let login_url = format!("{}/index.php/login/v2", base.as_str().trim_end_matches('/'));
        let mut response = guarded_service_client()
            .post(&login_url)
            .send()
            .await
            .map_err(|e| AppError::external_error(format!("Could not reach Nextcloud: {}", describe_error(&e))))?;

        if !response.status().is_success() {
            return Err(AppError::external_error(format!(
                "Nextcloud login initiation failed (HTTP {})",
                response.status().as_u16()
            )));
        }

        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| AppError::external_error(format!("Failed to read the Nextcloud response: {e}")))?
        {
            if body.len() + chunk.len() > NEXTCLOUD_MAX_RESPONSE {
                return Err(AppError::external_error("That address didn't answer like a Nextcloud server"));
            }
            body.extend_from_slice(&chunk);
        }
        let json: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|e| AppError::external_error(format!("Failed to parse the Nextcloud response: {e}")))?;

        let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
        let (Some(login_url), Some(poll_token), Some(poll_endpoint)) =
            (text(&json["login"]), text(&json["poll"]["token"]), text(&json["poll"]["endpoint"]))
        else {
            return Err(AppError::external_error("That address didn't answer like a Nextcloud server"));
        };
        ensure_same_host(&base, &poll_endpoint)?;

        Ok(NextcloudLoginData { login_url, poll_token, poll_endpoint })
    }

    // Save Nextcloud credentials (from the login flow) as the user's sync target. The target save
    // keeps the legacy Users columns in step.
    pub async fn save_nextcloud_credentials(&self, user_id: i32, nextcloud_url: &str, app_password: &str, login_name: &str) -> AppResult<()> {
        self.sync_target_save(user_id, crate::services::sync::engine_db::TargetKind::Nextcloud, nextcloud_url, login_name, app_password).await?;
        Ok(())
    }

    // Save an external gpodder server as the user's sync target (replacing any other). The caller
    // starts the first (full) sync. Castaway's device on that server is chosen by the sync engine,
    // never another client's.
    pub async fn add_gpodder_server(&self, user_id: i32, gpodder_url: &str, username: &str, password: &str) -> AppResult<bool> {
        self.sync_target_save(user_id, crate::services::sync::engine_db::TargetKind::Gpodder, gpodder_url, username, password).await?;
        Ok(true)
    }

    // Encrypt password using Fernet - matches Python encryption
    pub async fn encrypt_password(&self, password: &str) -> AppResult<String> {
        use fernet::Fernet;
        
        // Get encryption key from app settings (base64 string)
        let encryption_key = self.get_encryption_key().await?;
        let fernet = Fernet::new(&encryption_key)
            .ok_or_else(|| AppError::internal("Failed to create Fernet cipher"))?;
        
        let encrypted = fernet.encrypt(password.as_bytes());
        Ok(encrypted)
    }

    // Get encryption key from app settings
    pub(crate) async fn get_encryption_key(&self) -> AppResult<String> {
        dialect_match!(self, {
            pg(pool) => {
                // Try as string first (new format), fallback to bytes (old format)
                let row = q::query(r#"SELECT encryptionkey FROM "AppSettings" LIMIT 1"#)
                    .fetch_optional(pool)
                    .await?;
                
                if let Some(row) = row {
                    // Try string first
                    if let Ok(key_string) = row.try_get::<String, _>("encryptionkey") {
                        return Ok(key_string);
                    }
                    // Fallback to bytes and convert to string
                    let key_bytes: Option<Vec<u8>> = row.try_get("encryptionkey")?;
                    if let Some(bytes) = key_bytes {
                        String::from_utf8(bytes)
                            .map_err(|e| AppError::internal(&format!("Invalid UTF-8 in encryption key: {}", e)))
                    } else {
                        Err(AppError::internal("Encryption key not found"))
                    }
                } else {
                    Err(AppError::internal("App settings not found"))
                }
            },
        })
    }

    // Get gPodder settings - matches Python get_gpodder_settings function exactly
    pub async fn get_gpodder_settings(&self, user_id: i32) -> AppResult<Option<serde_json::Value>> {
        dialect_match!(self, {
            pg(pool) => {
                let row = q::query(r#"SELECT gpodderurl, gpodderloginname, pod_sync_type FROM "Users" WHERE userid = $1"#)
                    .bind(user_id)
                    .fetch_optional(pool)
                    .await?;
                
                if let Some(row) = row {
                    let url: Option<String> = row.try_get("gpodderurl")?;
                    let username: Option<String> = row.try_get("gpodderloginname")?;
                    let sync_type: Option<String> = row.try_get("pod_sync_type")?;
                    
                    if url.is_some() && username.is_some() {
                        Ok(Some(serde_json::json!({
                            "gpodderurl": url.unwrap_or_default(),
                            "gpoddertoken": "", // Frontend expects this field but it's not used for display
                            "sync_type": sync_type.unwrap_or_default()
                        })))
                    } else {
                        Ok(None)
                    }
                } else {
                    Ok(None)
                }
            },
        })
    }

    // Check gPodder settings - matches Python check_gpodder_settings function exactly
    pub async fn check_gpodder_settings(&self, user_id: i32) -> AppResult<bool> {
        dialect_match!(self, {
            pg(pool) => {
                let row = q::query(r#"SELECT gpodderurl, gpodderloginname FROM "Users" WHERE userid = $1"#)
                    .bind(user_id)
                    .fetch_optional(pool)
                    .await?;
                
                if let Some(row) = row {
                    let url: Option<String> = row.try_get("gpodderurl")?;
                    let username: Option<String> = row.try_get("gpodderloginname")?;
                    Ok(url.is_some() && username.is_some())
                } else {
                    Ok(false)
                }
            },
        })
    }

    // Find episode ID by URL for user
    pub(super) async fn find_episode_by_url(&self, user_id: i32, episode_url: &str) -> AppResult<Option<i32>> {
        dialect_match!(self, {
            pg(pool) => {
                let row = q::query(r#"
                    SELECT e.episodeid 
                    FROM "Episodes" e 
                    JOIN "Podcasts" p ON e.feedid = p.feedid 
                    WHERE e.episodeurl = $1 AND p.userid = $2
                "#)
                    .bind(episode_url)
                    .bind(user_id)
                    .fetch_optional(pool)
                    .await?;
                
                if let Some(row) = row {
                    Ok(Some(row.try_get("episodeid")?))
                } else {
                    Ok(None)
                }
            },
        })
    }

    // Get gPodder status - matches Python get_user_gpodder_status function exactly
    pub async fn gpodder_get_status(&self, user_id: i32) -> AppResult<GpodderStatus> {
        dialect_match!(self, {
            pg(pool) => {
                let row = q::query(r#"SELECT pod_sync_type, gpodderurl FROM "Users" WHERE userid = $1"#)
                    .bind(user_id)
                    .fetch_optional(pool)
                    .await?;
                
                if let Some(row) = row {
                    let sync_type: Option<String> = row.try_get("pod_sync_type")?;
                    let gpodder_url: Option<String> = row.try_get("gpodderurl")?;
                    
                    let sync_type = sync_type.unwrap_or_else(|| "None".to_string());
                    
                    Ok(GpodderStatus {
                        sync_type: sync_type.clone(),
                        gpodder_url,
                    })
                } else {
                    Ok(GpodderStatus {
                        sync_type: "None".to_string(),
                        gpodder_url: None,
                    })
                }
            },
        })
    }

    // Decrypt password using Fernet - matches Python encryption
    pub async fn decrypt_password(&self, encrypted_password: &str) -> AppResult<String> {
        use fernet::Fernet;
        
        // Get encryption key from app settings (base64 string)
        let encryption_key = self.get_encryption_key().await?;
        let fernet = Fernet::new(&encryption_key)
            .ok_or_else(|| AppError::internal("Failed to create Fernet cipher"))?;
        
        let decrypted = fernet.decrypt(encrypted_password)
            .map_err(|_e| AppError::internal(&format!("Failed to decrypt password: Fernet decryption error")))?;
        
        String::from_utf8(decrypted)
            .map_err(|e| AppError::internal(&format!("Invalid UTF-8 in decrypted password: {}", e)))
    }

    /// Delete gpodder API sessions that expired more than a day ago. Expired sessions are
    /// already refused at login; this only stops the table growing (the day of slack covers
    /// clock/timezone skew between the writer and the database). Returns the rows deleted.
    pub async fn cleanup_expired_gpodder_sessions(&self) -> AppResult<u64> {
        let deleted = dialect_match!(self, {
            pg(pool) => q::query(r#"DELETE FROM "GpodderSessions" WHERE ExpiresAt < NOW() - INTERVAL '1 day'"#)
                .execute(pool)
                .await?
                .rows_affected(),
        });
        tracing::debug!("Cleaned up {} expired gpodder sessions", deleted);
        Ok(deleted)
    }

    // Turn on the Castaway gpodder server for a user. Clients log in with the user's password or
    // an app password, so no token is generated. An external server the user already syncs with
    // keeps its settings ("both"). The user's current listening state is published to the sync
    // log so clients get it on their first sync.
    pub async fn set_gpodder_internal_sync(&self, user_id: i32) -> AppResult<serde_json::Value> {
        let device_name = self.sync_ensure_castaway_device(user_id).await?;
        dialect_match!(self, {
            pg(pool) => {
                q::query(r#"UPDATE "Users" SET gpodderserverenabled = TRUE, defaultgpodderdevice = $1 WHERE userid = $2"#)
                    .bind(&device_name)
                    .bind(user_id)
                    .execute(pool)
                    .await?;
            },
        });
        self.sync_mirror_sync_type(user_id).await?;
        crate::services::sync::invalidate_sync_enabled(user_id);

        match self.gpodder_publish_episode_state(user_id).await {
            Ok(n) => tracing::debug!("Published {} episode states to the sync log for user {}", n, user_id),
            Err(e) => tracing::warn!("Publishing episode state for user {} failed: {}", user_id, e),
        }

        Ok(serde_json::json!({
            "device_name": device_name,
            "device_id": device_name,
            "success": true
        }))
    }

    // Turn off the Castaway gpodder server. An external target keeps syncing.
    pub async fn disable_gpodder_internal_sync(&self, user_id: i32) -> AppResult<bool> {
        dialect_match!(self, {
            pg(pool) => {
                q::query(r#"UPDATE "Users" SET gpodderserverenabled = FALSE WHERE userid = $1"#)
                    .bind(user_id)
                    .execute(pool)
                    .await?;
            },
        });
        self.sync_mirror_sync_type(user_id).await?;
        crate::services::sync::invalidate_sync_enabled(user_id);
        Ok(true)
    }

    // Remove GPodder sync settings for a user - matches Python remove_gpodder_settings function exactly
    pub async fn remove_gpodder_settings(&self, user_id: i32) -> AppResult<bool> {
        dialect_match!(self, {
            pg(pool) => {
                let mut tx = q::begin(pool).await?;
                
                // First delete any device records
                q::query(r#"DELETE FROM "GpodderDevices" WHERE userid = $1"#)
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await?;
                
                q::query(r#"DELETE FROM "GpodderSyncState" WHERE userid = $1"#)
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await?;

                q::query(r#"DELETE FROM "SyncTargets" WHERE userid = $1"#)
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await?;
                
                // Then clear GPodder settings from user record
                q::query(r#"
                    UPDATE "Users"
                    SET gpodderurl = '', gpodderloginname = '', gpoddertoken = '', pod_sync_type = 'None', gpodderserverenabled = FALSE
                    WHERE userid = $1
                "#)
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await?;
                
                tx.commit().await?;
                crate::services::sync::invalidate_sync_enabled(user_id); // GpodderServerEnabled changed
                Ok(true)
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{ensure_same_host, nextcloud_base_url};

    #[test]
    fn a_nextcloud_address_is_just_a_server() {
        for ok in ["https://cloud.example.com", "https://cloud.example.com/nextcloud/", "http://127.0.0.1:8080", " https://cloud.example.com "] {
            assert!(nextcloud_base_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "ftp://cloud.example.com",
            "cloud.example.com",
            "https://cloud.example.com/?redirect=",
            "https://cloud.example.com/#frag",
            "https://user:secret@cloud.example.com",
            "file:///etc/passwd",
            "",
        ] {
            assert!(nextcloud_base_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_poll_endpoint_stays_on_the_nextcloud_host() {
        let base = nextcloud_base_url("https://cloud.example.com").unwrap();
        assert!(ensure_same_host(&base, "https://cloud.example.com/login/v2/poll").is_ok());
        assert!(ensure_same_host(&base, "https://CLOUD.example.com/index.php/login/v2/poll").is_ok());
        for bad in [
            "https://evil.example.com/login/v2/poll",
            "http://169.254.169.254/latest/meta-data/",
            "gopher://cloud.example.com/",
            "not a url",
        ] {
            assert!(ensure_same_host(&base, bad).is_err(), "{bad}");
        }
    }
}

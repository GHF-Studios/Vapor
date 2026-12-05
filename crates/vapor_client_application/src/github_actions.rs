//! GitHub authorization and repository-scoped Actions runner access.
//!
//! GitHub Actions is a dispatch bridge for Vapor-managed work. This module
//! owns only the narrow GitHub API operations needed to register and remove a
//! repository runner; it never checks out source or runs build tasks.

use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use vapor_core::VaporInstallation;

mod runner;
pub use runner::{ActionsRunner, ActionsRunnerStatus, RunnerLifecycleState};

const CLIENT_ID: &str = "Iv23liHUxldls06jaFzN";
const REPOSITORY: &str = "GHF-Studios/Vapor-Client";
const OAUTH_ORIGIN: &str = "https://github.com";
const API_ORIGIN: &str = "https://api.github.com";
const TOKEN_FILE: &str = "authorization.json";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Local GitHub authorization and runner management for the Vapor-Client repo.
#[derive(Debug, Clone)]
pub struct GitHubActionsBridge {
    root: PathBuf,
}

/// User-facing information for an in-progress GitHub Device Flow.
pub struct GitHubAuthorizationFlow {
    /// GitHub page where the user enters the displayed code.
    pub verification_uri: String,
    /// One-time code displayed to the user; it is not an access token.
    pub user_code: String,
    deadline: Instant,
    interval: Duration,
    device_code: String,
    client: Client,
}

/// Result of polling GitHub Device Flow once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubAuthorizationProgress {
    /// Authorization is pending; poll again after this duration.
    Waiting { poll_after: Duration },
    /// The user denied authorization.
    Denied,
    /// The one-time authorization expired.
    Expired,
    /// GitHub granted app access and the rotating refresh token is stored.
    Authorized,
}

/// Local state of the rotating GitHub App authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubAuthorizationStatus {
    /// No local authorization file exists.
    NotAuthorized,
    /// A locally stored refresh token has not expired.
    Authorized,
    /// A local refresh token exists but has expired.
    Expired,
}

/// A short-lived GitHub runner registration/removal token.
///
/// Keep this value in memory and pass it directly to the runner configuration
/// operation. It is intentionally not serializable or persisted by this API.
pub struct RunnerRegistrationToken(String);

#[derive(Debug, Serialize, Deserialize)]
struct StoredAuthorization {
    refresh_token: String,
    refresh_expires_at_unix: u64,
}

#[derive(Debug, Deserialize)]
struct StartedDeviceFlow {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct DevicePollResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    refresh_token_expires_in: Option<u64>,
    error: Option<String>,
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    refresh_token_expires_in: Option<u64>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegistrationTokenResponse {
    token: String,
}

#[derive(Debug, Deserialize)]
struct RunnerListResponse {
    runners: Vec<GitHubRunner>,
}

/// A registered GitHub repository runner.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GitHubRunner {
    /// GitHub's repository-scoped runner identifier.
    pub id: u64,
    /// Runner name selected when Vapor configured it.
    pub name: String,
    /// GitHub's current runner status.
    pub status: String,
    /// Whether this runner is accepting work.
    pub busy: bool,
}

impl GitHubActionsBridge {
    /// Discover bridge state under the active Vapor User Data root.
    pub fn discover() -> Result<Self, GitHubActionsError> {
        let installation =
            VaporInstallation::discover().map_err(GitHubActionsError::Installation)?;
        Ok(Self::new(&installation.user_data_root()))
    }

    /// Construct bridge state under the active Vapor User Data root.
    pub fn new(user_data_root: &Path) -> Self {
        Self {
            root: user_data_root.join("integrations/github-actions"),
        }
    }

    /// Begin user-mediated GitHub Device Flow authorization.
    pub fn begin_authorization(&self) -> Result<GitHubAuthorizationFlow, GitHubActionsError> {
        let client = http_client()?;
        let response = client
            .post(format!("{OAUTH_ORIGIN}/login/device/code"))
            .header("Accept", "application/json")
            .form(&[("client_id", CLIENT_ID), ("scope", "offline_access")])
            .send()
            .map_err(GitHubActionsError::Network)?;
        let started: StartedDeviceFlow = successful_json("start GitHub Device Flow", response)?;
        if started.device_code.is_empty()
            || started.user_code.is_empty()
            || !started.verification_uri.starts_with("https://github.com/")
            || started.expires_in == 0
        {
            return Err(GitHubActionsError::InvalidResponse(
                "GitHub returned invalid Device Flow details",
            ));
        }
        Ok(GitHubAuthorizationFlow {
            verification_uri: started.verification_uri,
            user_code: started.user_code,
            deadline: Instant::now() + Duration::from_secs(started.expires_in),
            interval: Duration::from_secs(started.interval.unwrap_or(5).max(1)),
            device_code: started.device_code,
            client,
        })
    }

    /// Poll the user-approved Device Flow once and persist only the refresh token.
    pub fn advance_authorization(
        &self,
        flow: &mut GitHubAuthorizationFlow,
    ) -> Result<GitHubAuthorizationProgress, GitHubActionsError> {
        if Instant::now() >= flow.deadline {
            return Ok(GitHubAuthorizationProgress::Expired);
        }
        let response = flow
            .client
            .post(format!("{OAUTH_ORIGIN}/login/oauth/access_token"))
            .header("Accept", "application/json")
            .form(&[
                ("client_id", CLIENT_ID),
                ("device_code", flow.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .map_err(GitHubActionsError::Network)?;
        let result: DevicePollResponse = successful_json("poll GitHub Device Flow", response)?;
        flow.interval =
            Duration::from_secs(result.interval.unwrap_or(flow.interval.as_secs()).max(1));
        if let Some(error) = result.error.as_deref() {
            match error {
                "authorization_pending" => {
                    return Ok(GitHubAuthorizationProgress::Waiting {
                        poll_after: flow.interval,
                    });
                }
                "slow_down" => {
                    flow.interval = flow.interval.saturating_add(Duration::from_secs(5));
                    return Ok(GitHubAuthorizationProgress::Waiting {
                        poll_after: flow.interval,
                    });
                }
                "access_denied" => return Ok(GitHubAuthorizationProgress::Denied),
                "expired_token" => return Ok(GitHubAuthorizationProgress::Expired),
                _ => return Err(GitHubActionsError::OAuth(error.to_owned())),
            }
        }
        let refresh_token = result
            .refresh_token
            .filter(|value| !value.is_empty())
            .ok_or(GitHubActionsError::InvalidResponse(
                "GitHub authorization did not return a refresh token",
            ))?;
        if result.access_token.as_deref().is_none_or(str::is_empty) {
            return Err(GitHubActionsError::InvalidResponse(
                "GitHub authorization did not return an access token",
            ));
        }
        let lifetime =
            result
                .refresh_token_expires_in
                .ok_or(GitHubActionsError::InvalidResponse(
                    "GitHub authorization omitted refresh token expiry",
                ))?;
        self.store_authorization(&StoredAuthorization {
            refresh_token,
            refresh_expires_at_unix: unix_now().saturating_add(lifetime),
        })?;
        Ok(GitHubAuthorizationProgress::Authorized)
    }

    /// Return the registered runner rows for the configured repository.
    pub fn runners(&self) -> Result<Vec<GitHubRunner>, GitHubActionsError> {
        let token = self.access_token()?;
        let response = api_client()?
            .get(format!(
                "{API_ORIGIN}/repos/{REPOSITORY}/actions/runners?per_page=100"
            ))
            .bearer_auth(token)
            .send()
            .map_err(GitHubActionsError::Network)?;
        let result: RunnerListResponse = successful_json("list GitHub Actions runners", response)?;
        Ok(result.runners)
    }

    /// Inspect local authorization without contacting GitHub.
    pub fn authorization_status(&self) -> Result<GitHubAuthorizationStatus, GitHubActionsError> {
        match self.read_authorization() {
            Ok(stored) if stored.refresh_expires_at_unix > unix_now() => {
                Ok(GitHubAuthorizationStatus::Authorized)
            }
            Ok(_) => Ok(GitHubAuthorizationStatus::Expired),
            Err(GitHubActionsError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound =>
            {
                Ok(GitHubAuthorizationStatus::NotAuthorized)
            }
            Err(error) => Err(error),
        }
    }

    /// Remove the locally stored rotating refresh token without changing the
    /// GitHub App installation or the user's GitHub authorization.
    pub fn clear_local_authorization(&self) -> Result<(), GitHubActionsError> {
        match fs::remove_file(self.token_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(io_error(
                "remove local GitHub authorization",
                &self.token_path(),
                source,
            )),
        }
    }

    /// Create an ephemeral repository registration token for one runner setup.
    pub fn registration_token(&self) -> Result<RunnerRegistrationToken, GitHubActionsError> {
        self.runner_token("registration-token")
    }

    /// Create an ephemeral repository removal token for one runner removal.
    pub fn removal_token(&self) -> Result<RunnerRegistrationToken, GitHubActionsError> {
        self.runner_token("remove-token")
    }

    /// Remove one exact registered runner through GitHub's repository API.
    pub fn remove_runner(&self, runner_id: u64) -> Result<(), GitHubActionsError> {
        let token = self.access_token()?;
        let response = api_client()?
            .delete(format!(
                "{API_ORIGIN}/repos/{REPOSITORY}/actions/runners/{runner_id}"
            ))
            .bearer_auth(token)
            .send()
            .map_err(GitHubActionsError::Network)?;
        if response.status().as_u16() != 204 {
            return Err(http_status("remove GitHub Actions runner", response));
        }
        Ok(())
    }

    fn runner_token(&self, kind: &str) -> Result<RunnerRegistrationToken, GitHubActionsError> {
        let token = self.access_token()?;
        let response = api_client()?
            .post(format!(
                "{API_ORIGIN}/repos/{REPOSITORY}/actions/runners/{kind}"
            ))
            .bearer_auth(token)
            .send()
            .map_err(GitHubActionsError::Network)?;
        let result: RegistrationTokenResponse =
            successful_json("create ephemeral runner token", response)?;
        if result.token.is_empty() {
            return Err(GitHubActionsError::InvalidResponse(
                "GitHub returned an empty runner token",
            ));
        }
        Ok(RunnerRegistrationToken(result.token))
    }

    fn access_token(&self) -> Result<String, GitHubActionsError> {
        let stored = self.read_authorization()?;
        if stored.refresh_expires_at_unix <= unix_now() {
            return Err(GitHubActionsError::AuthorizationExpired);
        }
        let client = http_client()?;
        let response = client
            .post(format!("{OAUTH_ORIGIN}/login/oauth/access_token"))
            .header("Accept", "application/json")
            .form(&[
                ("client_id", CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", stored.refresh_token.as_str()),
            ])
            .send()
            .map_err(GitHubActionsError::Network)?;
        let token: TokenResponse = successful_json("refresh GitHub authorization", response)?;
        if let Some(error) = token.error {
            return Err(GitHubActionsError::OAuth(error));
        }
        let access_token = token.access_token.filter(|value| !value.is_empty()).ok_or(
            GitHubActionsError::InvalidResponse("GitHub token refresh omitted its access token"),
        )?;
        let refresh_token = token
            .refresh_token
            .filter(|value| !value.is_empty())
            .ok_or(GitHubActionsError::InvalidResponse(
                "GitHub token refresh omitted its rotating refresh token",
            ))?;
        let lifetime =
            token
                .refresh_token_expires_in
                .ok_or(GitHubActionsError::InvalidResponse(
                    "GitHub token refresh omitted refresh token expiry",
                ))?;
        self.store_authorization(&StoredAuthorization {
            refresh_token,
            refresh_expires_at_unix: unix_now().saturating_add(lifetime),
        })?;
        Ok(access_token)
    }

    fn token_path(&self) -> PathBuf {
        self.root.join(TOKEN_FILE)
    }

    fn store_authorization(
        &self,
        authorization: &StoredAuthorization,
    ) -> Result<(), GitHubActionsError> {
        fs::create_dir_all(&self.root).map_err(|source| {
            io_error("create GitHub authorization directory", &self.root, source)
        })?;
        set_private_permissions(&self.root, true)?;
        let path = self.token_path();
        atomic_private_write(&path, &encode_authorization(authorization)?)
    }

    fn read_authorization(&self) -> Result<StoredAuthorization, GitHubActionsError> {
        let path = self.token_path();
        let bytes = fs::read(&path)
            .map_err(|source| io_error("read GitHub authorization", &path, source))?;
        let stored = decode_authorization(&bytes)?;
        if stored.refresh_token.is_empty() {
            return Err(GitHubActionsError::InvalidResponse(
                "stored GitHub authorization is empty",
            ));
        }
        Ok(stored)
    }
}

impl RunnerRegistrationToken {
    /// Borrow the ephemeral token for the immediate runner configuration call.
    pub fn expose_for_runner_configuration(&self) -> &str {
        &self.0
    }
}

fn http_client() -> Result<Client, GitHubActionsError> {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(GitHubActionsError::Network)
}

fn api_client() -> Result<Client, GitHubActionsError> {
    Client::builder()
        .user_agent("Vapor Actions Bridge")
        .connect_timeout(Duration::from_secs(10))
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(GitHubActionsError::Network)
}

fn successful_json<T: for<'de> Deserialize<'de>>(
    action: &'static str,
    response: Response,
) -> Result<T, GitHubActionsError> {
    if !response.status().is_success() {
        return Err(http_status(action, response));
    }
    response.json().map_err(GitHubActionsError::Network)
}

fn http_status(action: &'static str, response: Response) -> GitHubActionsError {
    GitHubActionsError::HttpStatus {
        action,
        status: response.status().as_u16(),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn encode_authorization(
    authorization: &StoredAuthorization,
) -> Result<Vec<u8>, GitHubActionsError> {
    let json = serde_json::to_vec(authorization).map_err(GitHubActionsError::Json)?;
    #[cfg(windows)]
    {
        protect_for_current_windows_user(&json)
    }
    #[cfg(not(windows))]
    {
        Ok(json)
    }
}

fn decode_authorization(bytes: &[u8]) -> Result<StoredAuthorization, GitHubActionsError> {
    #[cfg(windows)]
    let plaintext = unprotect_for_current_windows_user(bytes)?;
    #[cfg(not(windows))]
    let plaintext = bytes.to_vec();
    serde_json::from_slice(&plaintext).map_err(GitHubActionsError::Json)
}

#[cfg(windows)]
fn protect_for_current_windows_user(bytes: &[u8]) -> Result<Vec<u8>, GitHubActionsError> {
    use windows_sys::Win32::{
        Foundation::{GetLastError, LocalFree},
        Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData},
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len())
            .map_err(|_| GitHubActionsError::InvalidResponse("authorization data is too large"))?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: input references a live byte slice for the call; all optional
    // parameters are null; Windows allocates output, which is copied and freed.
    let protected = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if protected == 0 {
        // SAFETY: GetLastError has no preconditions.
        return Err(GitHubActionsError::Protection(unsafe { GetLastError() }));
    }
    // SAFETY: a successful CryptProtectData returns an initialized buffer of
    // cbData bytes owned by this process.
    let encrypted =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    // SAFETY: CryptProtectData allocated pbData using LocalAlloc.
    unsafe { LocalFree(output.pbData.cast()) };
    Ok(encrypted)
}

#[cfg(windows)]
fn unprotect_for_current_windows_user(bytes: &[u8]) -> Result<Vec<u8>, GitHubActionsError> {
    use windows_sys::Win32::{
        Foundation::{GetLastError, LocalFree},
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
        },
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len())
            .map_err(|_| GitHubActionsError::InvalidResponse("authorization data is too large"))?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: input references a live byte slice for the call; all optional
    // parameters are null; Windows allocates output, which is copied and freed.
    let unprotected = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if unprotected == 0 {
        // SAFETY: GetLastError has no preconditions.
        return Err(GitHubActionsError::Protection(unsafe { GetLastError() }));
    }
    // SAFETY: a successful CryptUnprotectData returns an initialized buffer of
    // cbData bytes owned by this process.
    let plaintext =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    // SAFETY: CryptUnprotectData allocated pbData using LocalAlloc.
    unsafe { LocalFree(output.pbData.cast()) };
    Ok(plaintext)
}

fn atomic_private_write(path: &Path, bytes: &[u8]) -> Result<(), GitHubActionsError> {
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|source| io_error("create protected GitHub authorization", &temporary, source))?;
    if let Err(source) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(io_error(
            "write protected GitHub authorization",
            &temporary,
            source,
        ));
    }
    set_private_permissions(&temporary, false)?;
    if path.exists() {
        fs::remove_file(path)
            .map_err(|source| io_error("replace GitHub authorization", path, source))?;
    }
    fs::rename(&temporary, path)
        .map_err(|source| io_error("activate GitHub authorization", path, source))
}

fn set_private_permissions(path: &Path, directory: bool) -> Result<(), GitHubActionsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if directory { 0o700 } else { 0o600 }),
        )
        .map_err(|source| io_error("protect GitHub authorization", path, source))?;
    }
    #[cfg(windows)]
    {
        let _ = (path, directory);
    }
    Ok(())
}

fn io_error(action: &'static str, path: &Path, source: io::Error) -> GitHubActionsError {
    GitHubActionsError::Io {
        action,
        path: path.to_path_buf(),
        source,
    }
}

/// Errors from GitHub authorization and repository runner management.
#[derive(Debug)]
pub enum GitHubActionsError {
    /// The active Vapor installation could not be discovered.
    Installation(vapor_core::InstallationError),
    /// GitHub HTTP request or JSON response failed.
    Network(reqwest::Error),
    /// GitHub rejected the requested operation.
    HttpStatus { action: &'static str, status: u16 },
    /// GitHub OAuth returned a protocol error.
    OAuth(String),
    /// GitHub response violated the expected protocol.
    InvalidResponse(&'static str),
    /// The locally stored refresh token has expired; reauthorization is needed.
    AuthorizationExpired,
    /// Local authorization JSON failed to parse or serialize.
    Json(serde_json::Error),
    /// The operating system could not protect or unprotect the local token.
    Protection(u32),
    /// Protected authorization state could not be read or written.
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

impl std::fmt::Display for GitHubActionsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Installation(error) => {
                write!(formatter, "could not locate Vapor User Data: {error}")
            }
            other => write!(formatter, "GitHub Actions bridge error: {other:?}"),
        }
    }
}

impl std::error::Error for GitHubActionsError {}

#[cfg(test)]
mod tests {
    use super::{
        DevicePollResponse, GitHubActionsBridge, GitHubAuthorizationFlow,
        GitHubAuthorizationProgress, StoredAuthorization,
    };
    use std::time::{Duration, Instant};

    struct TestDirectory(std::path::PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "vapor-github-actions-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn device_flow_pending_and_slow_down_are_distinct() {
        let pending: DevicePollResponse =
            serde_json::from_str(r#"{"error":"authorization_pending"}"#).unwrap();
        assert_eq!(pending.error.as_deref(), Some("authorization_pending"));

        let slow: DevicePollResponse = serde_json::from_str(r#"{"error":"slow_down"}"#).unwrap();
        assert_eq!(slow.error.as_deref(), Some("slow_down"));
    }

    #[test]
    fn flow_keeps_poll_interval_and_expiry_as_local_state() {
        let now = Instant::now();
        let flow = GitHubAuthorizationFlow {
            verification_uri: "https://github.com/login/device".to_owned(),
            user_code: "ABCD-EFGH".to_owned(),
            deadline: now + Duration::from_secs(30),
            interval: Duration::from_secs(5),
            device_code: "opaque-device-code".to_owned(),
            client: reqwest::blocking::Client::new(),
        };
        assert!(flow.deadline > now);
        assert_eq!(flow.interval, Duration::from_secs(5));
        let _ = GitHubAuthorizationProgress::Waiting {
            poll_after: flow.interval,
        };
    }

    #[test]
    fn rotating_refresh_token_is_stored_in_vapor_user_data_and_can_be_cleared() {
        let temporary = TestDirectory::new();
        let bridge = GitHubActionsBridge::new(temporary.path());
        let authorization = StoredAuthorization {
            refresh_token: "ghr_test_only".to_owned(),
            refresh_expires_at_unix: super::unix_now().saturating_add(600),
        };

        bridge.store_authorization(&authorization).unwrap();
        assert_eq!(
            bridge.authorization_status().unwrap(),
            super::GitHubAuthorizationStatus::Authorized
        );
        assert!(bridge.token_path().starts_with(temporary.path()));
        assert_eq!(
            bridge.read_authorization().unwrap().refresh_token,
            "ghr_test_only"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(bridge.token_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        bridge.clear_local_authorization().unwrap();
        assert!(!bridge.token_path().exists());
        assert_eq!(
            bridge.authorization_status().unwrap(),
            super::GitHubAuthorizationStatus::NotAuthorized
        );
    }

    #[test]
    fn authorization_status_reports_missing_valid_and_expired_tokens_without_network() {
        let temporary = TestDirectory::new();
        let bridge = GitHubActionsBridge::new(temporary.path());
        assert_eq!(
            bridge.authorization_status().unwrap(),
            super::GitHubAuthorizationStatus::NotAuthorized
        );

        bridge
            .store_authorization(&StoredAuthorization {
                refresh_token: "ghr_valid_test_only".to_owned(),
                refresh_expires_at_unix: super::unix_now().saturating_add(600),
            })
            .unwrap();
        assert_eq!(
            bridge.authorization_status().unwrap(),
            super::GitHubAuthorizationStatus::Authorized
        );

        bridge
            .store_authorization(&StoredAuthorization {
                refresh_token: "ghr_expired_test_only".to_owned(),
                refresh_expires_at_unix: 1,
            })
            .unwrap();
        assert_eq!(
            bridge.authorization_status().unwrap(),
            super::GitHubAuthorizationStatus::Expired
        );
    }

    #[test]
    fn runner_payloads_are_version_pinned_and_platform_specific() {
        use super::runner::{RunnerPlatform, runner_release_asset};

        let linux = runner_release_asset(RunnerPlatform::LinuxX64);
        assert_eq!(linux.name, "actions-runner-linux-x64-2.338.2.tar.gz");
        assert_eq!(
            linux.sha256,
            "baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40"
        );

        let windows = runner_release_asset(RunnerPlatform::WindowsX64);
        assert_eq!(windows.name, "actions-runner-win-x64-2.338.2.zip");
        assert_eq!(
            windows.sha256,
            "a1f17aa987fc8158bc7521d284912267a0d01b7c2c4684b33c86783b5e8221cc"
        );
    }

    #[test]
    fn runner_payload_and_state_have_separate_vapor_owned_paths() {
        use super::runner::runner_paths;

        let temporary = TestDirectory::new();
        let paths = runner_paths(temporary.path());
        assert_eq!(
            paths.installation,
            temporary
                .path()
                .join("integrations/github-actions/tools/runner")
        );
        assert_eq!(
            paths.state,
            temporary
                .path()
                .join("integrations/github-actions/runner.json")
        );
        assert_ne!(
            paths.state,
            temporary
                .path()
                .join("integrations/github-actions/authorization.json")
        );
    }

    #[test]
    fn runner_teardown_recognizes_absent_background_services_and_tasks() {
        use super::runner::{
            RunnerState, is_missing_scheduled_task, is_missing_systemd_unit, is_task_not_running,
            parse_scheduled_task_state, parse_systemd_service_state, systemd_quote_argument,
            systemd_escape_path_value,
            user_service_path_at,
        };
        use std::path::Path;

        assert!(is_missing_systemd_unit(
            "systemctl --user disable --now vapor-actions-runner.service failed (exit status: 5): Unit vapor-actions-runner.service not loaded."
        ));
        assert!(is_missing_systemd_unit(
            "Failed to disable unit: Unit file vapor-actions-runner.service does not exist."
        ));
        assert!(!is_missing_systemd_unit(
            "Failed to connect to bus: No medium found"
        ));
        assert!(is_missing_scheduled_task(
            "schtasks failed: ERROR: The system cannot find the file specified."
        ));
        assert!(is_task_not_running(
            "schtasks failed: ERROR: The task is not currently running."
        ));

        assert!(parse_systemd_service_state("loaded", "active").unwrap());
        assert!(!parse_systemd_service_state("loaded", "inactive").unwrap());
        assert!(!parse_systemd_service_state("not-found", "").unwrap());
        assert!(parse_systemd_service_state("unknown", "").is_err());
        assert!(parse_systemd_service_state("loaded", "").is_err());
        assert!(
            parse_scheduled_task_state("TaskName: Vapor Actions Runner\nStatus: Running\n")
                .unwrap()
        );
        assert!(
            !parse_scheduled_task_state("TaskName: Vapor Actions Runner\nStatus: Ready\n").unwrap()
        );
        assert!(parse_scheduled_task_state("TaskName: Vapor Actions Runner\n").is_err());

        assert!(user_service_path_at(Path::new("relative/config")).is_err());
        assert_eq!(
            user_service_path_at(Path::new("/home/user with spaces/.config")).unwrap(),
            Path::new("/home/user with spaces/.config/systemd/user/vapor-actions-runner.service")
        );
        assert_eq!(
            systemd_escape_path_value(Path::new("/home/user with spaces/100%/runner\\bin"))
                .unwrap(),
            "/home/user\\x20with\\x20spaces/100%%/runner\\\\bin"
        );
        assert_eq!(
            systemd_quote_argument(Path::new("/home/user with spaces/runner")).unwrap(),
            "\"/home/user with spaces/runner\""
        );
        assert!(systemd_escape_path_value(Path::new("/tmp/runner\nunit")).is_err());

        let legacy = serde_json::json!({"version":1,"name":"vapor-linux-host","runner_id":123,"platform":"linux-x64"});
        let legacy: RunnerState = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.runner_id, Some(123));
        let pending = serde_json::json!({"version":1,"name":"vapor-linux-host","runner_id":null,"platform":"linux-x64"});
        let pending: RunnerState = serde_json::from_value(pending).unwrap();
        assert_eq!(pending.runner_id, None);
    }

    #[test]
    fn runner_zip_extraction_rejects_traversal_and_windows_path_aliases() {
        use super::runner::safe_zip_path;

        assert!(safe_zip_path("../outside.txt").is_err());
        assert!(safe_zip_path("folder/../../outside.txt").is_err());
        assert!(safe_zip_path("C:/outside.txt").is_err());
        assert!(safe_zip_path("folder\\outside.txt").is_err());
        assert_eq!(
            safe_zip_path("bin/Runner.Listener.exe").unwrap(),
            std::path::PathBuf::from("bin/Runner.Listener.exe")
        );
    }
}

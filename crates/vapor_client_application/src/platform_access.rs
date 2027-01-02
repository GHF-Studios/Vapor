//! Shared requester-side Platform SSH authorization and managed SSH operations.

use reqwest::blocking::{Client, Response};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Output},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use vapor_core::{OpenSshError, OpenSshProvider, OpenSshTools, VaporInstallation};

const DEFAULT_ORIGIN: &str = "https://vapor.ghf-studios.site";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const STATUS_FILE_SUFFIX: &str = ".json";

/// A requester-selected Platform SSH request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshAccessRequest {
    /// Human-readable reason presented to the approving operator.
    pub purpose: String,
    /// Requested temporary grant duration, limited to 1–8 hours.
    pub duration_hours: u8,
    /// Platform capability identifiers requested for the grant.
    pub capabilities: Vec<String>,
}

/// Opaque one-time Identity authorization state. Only the browser URL, code,
/// and expiration are exposed to frontends.
pub struct AuthorizationFlow {
    /// Identity verification URL to show/open for the user.
    pub verification_uri: String,
    /// Short code the user confirms in the browser.
    pub user_code: String,
    /// Expiration time for this one-time flow.
    pub expires_at: SystemTime,
    client: Client,
    origin: String,
    device_code: String,
    poll_interval: Duration,
    deadline: Instant,
    public_key: String,
    fingerprint: String,
    status_token: String,
    request: SshAccessRequest,
}

/// Progress from a single non-blocking Identity authorization poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationProgress {
    /// Identity has not yet been approved; poll again after this delay.
    Waiting { poll_after: Duration },
    /// The requester-only Platform request has been created.
    Submitted(SshRequestReceipt),
    /// The user denied the browser authorization.
    Denied,
    /// The one-time authorization expired.
    Expired,
}

/// Minimal receipt returned after Platform accepts the SSH request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshRequestReceipt {
    /// Platform request identifier.
    pub id: String,
    /// Fingerprint of the requester's public key.
    pub fingerprint: String,
    /// Initial server-side workflow status.
    pub status: String,
}

/// Requester-visible Platform approval and connection state.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshRequestStatus {
    /// Platform request identifier.
    pub id: String,
    /// Requester's registered public key fingerprint.
    pub fingerprint: String,
    /// Capabilities requested by the requester.
    pub requested_capabilities: Vec<String>,
    /// Capabilities granted by the operator.
    pub granted_capabilities: Vec<String>,
    /// Current server-side request status.
    pub status: String,
    /// Optional operator/helper detail.
    pub detail: Option<String>,
    /// Assigned temporary SSH username, present for active grants.
    pub username: Option<String>,
    /// Approved host name.
    pub host: String,
    /// Approved SSH port.
    pub port: u16,
    /// Grant expiration as Unix seconds.
    pub expires_at_unix: Option<i64>,
    /// Request row version.
    pub version: i64,
}

/// Captured result of a non-interactive remote command.
#[derive(Debug)]
pub struct SshCommandResult {
    /// Remote process exit code.
    pub exit_code: Option<i32>,
    /// Captured standard output.
    pub stdout: Vec<u8>,
    /// Captured standard error.
    pub stderr: Vec<u8>,
}

/// Shared Platform SSH access operations backed by Vapor root.
#[derive(Debug, Clone)]
pub struct PlatformAccess {
    root: PathBuf,
    tool_vapor_root: PathBuf,
    origin: String,
}

#[derive(Serialize)]
struct StartAuthorization<'a> {
    ssh_fingerprint: &'a str,
    purpose: &'a str,
    requested_capabilities: &'a [String],
    requested_duration_seconds: i64,
}

#[derive(Deserialize)]
struct StartedAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in_seconds: u64,
    poll_interval_seconds: u64,
}

#[derive(Serialize)]
struct PollAuthorization<'a> {
    device_code: &'a str,
}

#[derive(Deserialize)]
struct PolledAuthorization {
    status: String,
    credential_token: Option<String>,
    poll_interval_seconds: u64,
}

#[derive(Serialize)]
struct CreateRequest<'a> {
    public_key: &'a str,
    purpose: &'a str,
    requested_capabilities: &'a [String],
    requested_duration_seconds: i64,
    status_token: &'a str,
}

#[derive(Serialize, Deserialize)]
struct LocalRequestProof {
    id: String,
    status_token: String,
}

#[derive(Deserialize)]
struct ConnectionMetadata {
    host: String,
    port: u16,
    host_key: String,
}

impl PlatformAccess {
    /// Discover access storage from the active standalone Vapor installation.
    pub fn discover() -> Result<Self, PlatformAccessError> {
        let installation =
            VaporInstallation::discover().map_err(PlatformAccessError::Installation)?;
        let vapor_root = installation.vapor_root();
        let access_root = vapor_core::product_layout::platform_ssh_access_root(&vapor_root);
        Self::new_with_roots(vapor_root, access_root)
    }

    /// Construct access operations for an already resolved Vapor root root.
    pub fn new(vapor_root: PathBuf) -> Result<Self, PlatformAccessError> {
        let access_root =
            vapor_core::VaporRootLayout::from_root(vapor_root.clone()).platform_ssh_access();
        Self::new_with_roots(vapor_root, access_root)
    }

    fn new_with_roots(
        tool_vapor_root: PathBuf,
        access_root: PathBuf,
    ) -> Result<Self, PlatformAccessError> {
        let configured =
            std::env::var("VAPOR_PLATFORM_URL").unwrap_or_else(|_| DEFAULT_ORIGIN.to_owned());
        let origin = validate_origin(&configured)?;
        Ok(Self {
            root: access_root,
            tool_vapor_root,
            origin,
        })
    }

    /// Start Identity confirmation for one exact SSH request.
    pub fn begin_request(
        &self,
        request: SshAccessRequest,
    ) -> Result<AuthorizationFlow, PlatformAccessError> {
        validate_request(&request)?;
        self.ensure_private_directory()?;
        let tools = OpenSshProvider::discover_for_vapor_root(&self.tool_vapor_root)
            .ensure_installed()
            .map_err(PlatformAccessError::OpenSsh)?
            .tools;
        let private_key = self.root.join("id_ed25519");
        self.ensure_key_pair(&tools, &private_key)?;
        let public_path = public_key_path(&private_key);
        let public_key = fs::read_to_string(&public_path)
            .map_err(|source| io_error("read SSH public key", &public_path, source))?;
        let fingerprint = key_fingerprint(&tools, &public_path)?;
        let status_token = random_token()?;
        let client = request_client(Duration::from_secs(20))?;
        let requested_capabilities = request.capabilities.clone();
        let response = client
            .post(format!(
                "{}/api/identity/v1/cli/ssh-authorization/start",
                self.origin
            ))
            .json(&StartAuthorization {
                ssh_fingerprint: &fingerprint,
                purpose: request.purpose.trim(),
                requested_capabilities: &requested_capabilities,
                requested_duration_seconds: i64::from(request.duration_hours) * 3600,
            })
            .send()
            .map_err(PlatformAccessError::Network)?;
        if !response.status().is_success() {
            return Err(http_error("start Identity SSH authorization", response));
        }
        let started: StartedAuthorization =
            response.json().map_err(PlatformAccessError::Network)?;
        let lifetime = Duration::from_secs(started.expires_in_seconds).min(REQUEST_TIMEOUT);
        Ok(AuthorizationFlow {
            verification_uri: started.verification_uri,
            user_code: started.user_code,
            expires_at: SystemTime::now() + lifetime,
            client,
            origin: self.origin.clone(),
            device_code: started.device_code,
            poll_interval: Duration::from_secs(started.poll_interval_seconds.max(1)),
            deadline: Instant::now() + lifetime,
            public_key: public_key.trim().to_owned(),
            fingerprint,
            status_token,
            request,
        })
    }

    /// Poll Identity once and submit the Platform request only after approval.
    pub fn advance_request(
        &self,
        flow: &mut AuthorizationFlow,
    ) -> Result<AuthorizationProgress, PlatformAccessError> {
        if Instant::now() >= flow.deadline {
            return Ok(AuthorizationProgress::Expired);
        }
        let response = flow
            .client
            .post(format!(
                "{}/api/identity/v1/cli/ssh-authorization/poll",
                flow.origin
            ))
            .json(&PollAuthorization {
                device_code: &flow.device_code,
            })
            .send()
            .map_err(PlatformAccessError::Network)?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Ok(AuthorizationProgress::Waiting {
                poll_after: flow.poll_interval,
            });
        }
        if !response.status().is_success() {
            return Err(http_error("poll Identity SSH authorization", response));
        }
        let result: PolledAuthorization = response.json().map_err(PlatformAccessError::Network)?;
        flow.poll_interval = Duration::from_secs(result.poll_interval_seconds.max(1));
        match result.status.as_str() {
            "pending" => Ok(AuthorizationProgress::Waiting {
                poll_after: flow.poll_interval,
            }),
            "denied" => Ok(AuthorizationProgress::Denied),
            "approved" => {
                let credential =
                    result
                        .credential_token
                        .ok_or(PlatformAccessError::InvalidResponse(
                            "approved authorization omitted its credential",
                        ))?;
                let response = flow
                    .client
                    .post(format!("{}/api/ssh-access/requests", flow.origin))
                    .bearer_auth(credential)
                    .json(&CreateRequest {
                        public_key: &flow.public_key,
                        purpose: flow.request.purpose.trim(),
                        requested_capabilities: &flow.request.capabilities,
                        requested_duration_seconds: i64::from(flow.request.duration_hours) * 3600,
                        status_token: &flow.status_token,
                    })
                    .send()
                    .map_err(PlatformAccessError::Network)?;
                if !response.status().is_success() {
                    return Err(http_error("submit Platform SSH request", response));
                }
                let receipt: SshRequestReceipt =
                    response.json().map_err(PlatformAccessError::Network)?;
                validate_request_id(&receipt.id)?;
                if receipt.fingerprint != flow.fingerprint {
                    return Err(PlatformAccessError::InvalidResponse(
                        "Platform returned a different SSH fingerprint",
                    ));
                }
                self.persist_proof(&LocalRequestProof {
                    id: receipt.id.clone(),
                    status_token: flow.status_token.clone(),
                })?;
                Ok(AuthorizationProgress::Submitted(receipt))
            }
            _ => Err(PlatformAccessError::InvalidResponse(
                "Identity returned an unknown authorization status",
            )),
        }
    }

    /// Fetch statuses only for request IDs whose proof is stored locally.
    pub fn list_status(&self) -> Result<Vec<SshRequestStatus>, PlatformAccessError> {
        let mut statuses = Vec::new();
        for proof in self.read_proofs()? {
            statuses.push(self.status(&proof.id)?);
        }
        statuses.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(statuses)
    }

    /// Fetch one request status using its machine-local bearer proof.
    pub fn status(&self, request_id: &str) -> Result<SshRequestStatus, PlatformAccessError> {
        let proof = self.read_proof(request_id)?;
        let client = request_client(Duration::from_secs(20))?;
        let response = client
            .get(request_status_url(&self.origin, request_id)?)
            .bearer_auth(proof.status_token)
            .send()
            .map_err(PlatformAccessError::Network)?;
        if !response.status().is_success() {
            return Err(http_error("read Platform SSH status", response));
        }
        response.json().map_err(PlatformAccessError::Network)
    }

    /// Explicitly pin the SSH host key currently published over the trusted HTTPS origin.
    pub fn trust_host(&self, expected_fingerprint: &str) -> Result<String, PlatformAccessError> {
        let metadata = self.connection_metadata()?;
        let tools = OpenSshProvider::discover_for_vapor_root(&self.tool_vapor_root)
            .ensure_installed()
            .map_err(PlatformAccessError::OpenSsh)?
            .tools;
        let fingerprint = host_key_fingerprint(&tools, &self.tool_vapor_root, &metadata.host_key)?;
        if fingerprint != expected_fingerprint {
            return Err(PlatformAccessError::FingerprintMismatch {
                expected: expected_fingerprint.to_owned(),
                actual: fingerprint,
            });
        }
        self.ensure_private_directory()?;
        let known_hosts = self.root.join("known_hosts");
        let host = host_field(&metadata.host, metadata.port);
        let line = format!("{host} {}\n", metadata.host_key.trim());
        atomic_private_write(&known_hosts, line.as_bytes())?;
        Ok(fingerprint)
    }

    /// Read and fingerprint the HTTPS-authenticated SSH host key without pinning it.
    pub fn host_fingerprint(&self) -> Result<String, PlatformAccessError> {
        let metadata = self.connection_metadata()?;
        let tools = OpenSshProvider::discover_for_vapor_root(&self.tool_vapor_root)
            .ensure_installed()
            .map_err(PlatformAccessError::OpenSsh)?
            .tools;
        host_key_fingerprint(&tools, &self.tool_vapor_root, &metadata.host_key)
    }

    fn connection_metadata(&self) -> Result<ConnectionMetadata, PlatformAccessError> {
        let client = request_client(Duration::from_secs(15))?;
        let response = client
            .get(format!("{}/api/ssh-access/connection", self.origin))
            .send()
            .map_err(PlatformAccessError::Network)?;
        if !response.status().is_success() {
            return Err(http_error("read SSH connection metadata", response));
        }
        let metadata: ConnectionMetadata = response.json().map_err(PlatformAccessError::Network)?;
        validate_metadata(&metadata)?;
        Ok(metadata)
    }

    /// Execute a non-interactive remote command after validating active grant and host key.
    pub fn execute(
        &self,
        request_id: &str,
        command: &[OsString],
    ) -> Result<SshCommandResult, PlatformAccessError> {
        if command.is_empty() {
            return Err(PlatformAccessError::EmptyCommand);
        }
        let (status, tools) = self.authorized_tools(request_id)?;
        let remote = command
            .iter()
            .map(|argument| {
                let argument = argument
                    .to_str()
                    .ok_or(PlatformAccessError::NonUnicodeCommand)?;
                Ok(shell_quote(argument))
            })
            .collect::<Result<Vec<_>, PlatformAccessError>>()?
            .join(" ");
        let output = tools
            .ssh_command(ssh_arguments(
                &status,
                self.identity_path(),
                self.root.join("known_hosts"),
                Some(&remote),
            )?)
            .map_err(PlatformAccessError::OpenSsh)?
            .output()
            .map_err(|source| io_error("run managed SSH command", tools.ssh(), source))?;
        Ok(command_result(output))
    }

    /// Start an interactive SSH connection with inherited terminal streams.
    pub fn connect(&self, request_id: &str) -> Result<Child, PlatformAccessError> {
        let (status, tools) = self.authorized_tools(request_id)?;
        tools
            .spawn_interactive(ssh_arguments(
                &status,
                self.identity_path(),
                self.root.join("known_hosts"),
                None,
            )?)
            .map_err(PlatformAccessError::OpenSsh)
    }

    /// Remove this machine's private key and requester proofs; it does not revoke server grants.
    pub fn remove_key(&self) -> Result<(), PlatformAccessError> {
        for path in [self.identity_path(), public_key_path(&self.identity_path())] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(source) => return Err(io_error("remove local SSH key", &path, source)),
            }
        }
        for proof in self.read_proofs()? {
            let path = self.proof_path(&proof.id);
            let _ = fs::remove_file(path);
        }
        Ok(())
    }

    fn authorized_tools(
        &self,
        id: &str,
    ) -> Result<(SshRequestStatus, OpenSshTools), PlatformAccessError> {
        let status = self.status(id)?;
        let expiry = status
            .expires_at_unix
            .ok_or(PlatformAccessError::GrantNotActive)?;
        if status.status != "active" || expiry <= unix_now() {
            return Err(PlatformAccessError::GrantNotActive);
        }
        if status.host.trim().is_empty()
            || status.port == 0
            || status.username.as_deref().is_none_or(str::is_empty)
        {
            return Err(PlatformAccessError::InvalidResponse(
                "active grant omitted its SSH host or username",
            ));
        }
        let known_hosts = self.root.join("known_hosts");
        if !known_hosts.is_file() {
            return Err(PlatformAccessError::HostKeyNotTrusted);
        }
        let tools = OpenSshProvider::discover_for_vapor_root(&self.tool_vapor_root)
            .ensure_installed()
            .map_err(PlatformAccessError::OpenSsh)?
            .tools;
        tools.validate().map_err(PlatformAccessError::OpenSsh)?;
        Ok((status, tools))
    }

    fn identity_path(&self) -> PathBuf {
        self.root.join("id_ed25519")
    }
    fn ensure_private_directory(&self) -> Result<(), PlatformAccessError> {
        #[cfg(unix)]
        {
            fs::create_dir_all(&self.root)
                .map_err(|source| io_error("create SSH access directory", &self.root, source))?;
            set_private_permissions(&self.root, true)
        }
        #[cfg(windows)]
        {
            create_private_windows_directory(&self.root)
        }
    }
    fn ensure_key_pair(
        &self,
        tools: &OpenSshTools,
        private: &Path,
    ) -> Result<(), PlatformAccessError> {
        let public = public_key_path(private);
        let private_exists = validate_ssh_state_path(private, false)?;
        let public_exists = validate_ssh_state_path(&public, false)?;
        if private_exists && public_exists {
            set_private_permissions(private, false)?;
            let private_argument = private.to_string_lossy().into_owned();
            let output = tools
                .keygen(["-y", "-P", "", "-f", private_argument.as_str()])
                .map_err(PlatformAccessError::OpenSsh)?;
            if !output.status.success() {
                return Err(PlatformAccessError::InvalidResponse(
                    "stored SSH private key is unreadable",
                ));
            }
            let stored_public = fs::read_to_string(&public)
                .map_err(|source| io_error("read SSH public key", &public, source))?;
            if !same_public_key(&String::from_utf8_lossy(&output.stdout), &stored_public) {
                return Err(PlatformAccessError::KeyPairMismatch);
            }
            return Ok(());
        }
        if private_exists && !public_exists {
            set_private_permissions(private, false)?;
            let private_argument = private.to_string_lossy().into_owned();
            let output = tools
                .keygen(["-y", "-P", "", "-f", private_argument.as_str()])
                .map_err(PlatformAccessError::OpenSsh)?;
            if !output.status.success() {
                return Err(PlatformAccessError::InvalidResponse(
                    "stored SSH private key is unreadable",
                ));
            }
            atomic_private_write(&public, &output.stdout)?;
            return Ok(());
        }
        if private_exists || public_exists {
            return Err(PlatformAccessError::IncompleteKeyPair);
        }
        let private_argument = private.to_string_lossy().into_owned();
        let output = tools
            .keygen([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "Vapor temporary Platform access",
                "-f",
                private_argument.as_str(),
            ])
            .map_err(PlatformAccessError::OpenSsh)?;
        if !output.status.success() {
            return Err(PlatformAccessError::InvalidResponse(
                "managed ssh-keygen could not create the requester key",
            ));
        }
        set_private_permissions(private, false)?;
        Ok(())
    }
    fn proof_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("request-{id}{STATUS_FILE_SUFFIX}"))
    }
    fn persist_proof(&self, proof: &LocalRequestProof) -> Result<(), PlatformAccessError> {
        atomic_private_write(
            &self.proof_path(&proof.id),
            &serde_json::to_vec(proof).map_err(PlatformAccessError::Json)?,
        )
    }
    fn read_proof(&self, id: &str) -> Result<LocalRequestProof, PlatformAccessError> {
        self.ensure_private_directory()?;
        validate_request_id(id)?;
        let path = self.proof_path(id);
        set_private_permissions(&path, false)?;
        let bytes = fs::read(&path)
            .map_err(|source| io_error("read local SSH request proof", &path, source))?;
        let proof: LocalRequestProof =
            serde_json::from_slice(&bytes).map_err(PlatformAccessError::Json)?;
        if proof.id != id || proof.status_token.len() < 32 {
            return Err(PlatformAccessError::InvalidLocalProof);
        }
        Ok(proof)
    }
    fn read_proofs(&self) -> Result<Vec<LocalRequestProof>, PlatformAccessError> {
        self.ensure_private_directory()?;
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(io_error(
                    "list local SSH request proofs",
                    &self.root,
                    source,
                ));
            }
        };
        let mut proofs = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| {
                io_error("read SSH access directory entry", &self.root, source)
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(id) = name
                .strip_prefix("request-")
                .and_then(|name| name.strip_suffix(STATUS_FILE_SUFFIX))
            {
                proofs.push(self.read_proof(id)?);
            }
        }
        Ok(proofs)
    }
}

fn validate_request(request: &SshAccessRequest) -> Result<(), PlatformAccessError> {
    if request.purpose.trim().is_empty() {
        return Err(PlatformAccessError::InvalidRequest(
            "purpose cannot be empty",
        ));
    }
    if !(1..=8).contains(&request.duration_hours) {
        return Err(PlatformAccessError::InvalidRequest(
            "duration must be from 1 to 8 hours",
        ));
    }
    if request.capabilities.is_empty()
        || request.capabilities.iter().any(|value| {
            !matches!(
                value.as_str(),
                "vapor_deploy" | "vapor_service_control" | "host_admin"
            )
        })
    {
        return Err(PlatformAccessError::InvalidRequest(
            "at least one supported SSH capability is required",
        ));
    }
    if request
        .capabilities
        .iter()
        .any(|value| value == "host_admin")
        && request.capabilities.len() != 1
    {
        return Err(PlatformAccessError::InvalidRequest(
            "host_admin must be requested alone",
        ));
    }
    Ok(())
}

fn request_client(timeout: Duration) -> Result<Client, PlatformAccessError> {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(PlatformAccessError::Network)
}
fn validate_origin(value: &str) -> Result<String, PlatformAccessError> {
    let url = reqwest::Url::parse(value.trim_end_matches('/'))
        .map_err(|_| PlatformAccessError::InvalidOrigin)?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
    if (url.scheme() != "https" && !(url.scheme() == "http" && local))
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(PlatformAccessError::InvalidOrigin);
    }
    Ok(url.origin().ascii_serialization())
}
fn http_error(action: &'static str, mut response: Response) -> PlatformAccessError {
    let status = response.status().as_u16();
    let mut body = String::new();
    let _ = response.by_ref().take(2048).read_to_string(&mut body);
    PlatformAccessError::HttpStatus {
        action,
        status,
        detail: body.trim().to_owned(),
    }
}
fn random_token() -> Result<String, PlatformAccessError> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| PlatformAccessError::Randomness)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
fn validate_request_id(id: &str) -> Result<(), PlatformAccessError> {
    if id.len() != 36
        || !id.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return Err(PlatformAccessError::InvalidRequestId);
    }
    Ok(())
}
fn request_status_url(origin: &str, request_id: &str) -> Result<String, PlatformAccessError> {
    validate_request_id(request_id)?;
    Ok(format!("{origin}/api/ssh-access/requests/{request_id}"))
}
fn public_key_path(private: &Path) -> PathBuf {
    PathBuf::from(format!("{}.pub", private.display()))
}
fn key_fingerprint(tools: &OpenSshTools, path: &Path) -> Result<String, PlatformAccessError> {
    let output = tools
        .keygen(["-l", "-E", "sha256", "-f", path.to_string_lossy().as_ref()])
        .map_err(PlatformAccessError::OpenSsh)?;
    if !output.status.success() {
        return Err(PlatformAccessError::InvalidResponse(
            "ssh-keygen rejected the stored public key",
        ));
    }
    fingerprint_from_output(&output.stdout)
}
fn same_public_key(derived: &str, stored: &str) -> bool {
    fn fields(key: &str) -> Option<(&str, &str)> {
        let mut fields = key.split_whitespace();
        Some((fields.next()?, fields.next()?))
    }
    fields(derived).is_some() && fields(derived) == fields(stored)
}
fn host_key_fingerprint(
    tools: &OpenSshTools,
    vapor_root: &Path,
    host_key: &str,
) -> Result<String, PlatformAccessError> {
    if !host_key.starts_with("ssh-ed25519 ") || host_key.chars().any(char::is_control) {
        return Err(PlatformAccessError::InvalidResponse(
            "Platform host key is not a valid Ed25519 key line",
        ));
    }
    let nonce = random_token()?;
    let temporary_root =
        vapor_core::VaporRootLayout::from_root(vapor_root.to_path_buf()).temporary();
    fs::create_dir_all(&temporary_root)
        .map_err(|source| io_error("create Vapor temporary directory", &temporary_root, source))?;
    let path = temporary_root.join(format!("vapor-host-key-{}-{nonce}", std::process::id()));
    atomic_private_write(&path, format!("{host_key}\n").as_bytes())?;
    let output = tools
        .keygen(["-l", "-E", "sha256", "-f", path.to_string_lossy().as_ref()])
        .map_err(PlatformAccessError::OpenSsh);
    let _ = fs::remove_file(&path);
    let output = output?;
    if !output.status.success() {
        return Err(PlatformAccessError::InvalidResponse(
            "OpenSSH rejected Platform host key metadata",
        ));
    }
    fingerprint_from_output(&output.stdout)
}
fn fingerprint_from_output(output: &[u8]) -> Result<String, PlatformAccessError> {
    String::from_utf8_lossy(output)
        .split_whitespace()
        .find(|value| value.starts_with("SHA256:"))
        .map(str::to_owned)
        .ok_or(PlatformAccessError::InvalidResponse(
            "OpenSSH returned no SHA256 fingerprint",
        ))
}
fn validate_metadata(metadata: &ConnectionMetadata) -> Result<(), PlatformAccessError> {
    if metadata.port == 0
        || metadata.host.is_empty()
        || metadata
            .host
            .chars()
            .any(|character| !(character.is_ascii_alphanumeric() || matches!(character, '.' | '-')))
    {
        return Err(PlatformAccessError::InvalidResponse(
            "Platform host metadata is invalid",
        ));
    }
    if !metadata.host_key.starts_with("ssh-ed25519 ")
        || metadata.host_key.chars().any(char::is_control)
    {
        return Err(PlatformAccessError::InvalidResponse(
            "Platform host-key metadata is invalid",
        ));
    }
    Ok(())
}
fn host_field(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    }
}
fn ssh_arguments(
    status: &SshRequestStatus,
    identity: PathBuf,
    known_hosts: PathBuf,
    command: Option<&str>,
) -> Result<Vec<OsString>, PlatformAccessError> {
    let username = status
        .username
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or(PlatformAccessError::GrantNotActive)?;
    if status.host.is_empty()
        || !status
            .host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        || !username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(PlatformAccessError::InvalidResponse(
            "SSH host or username contains unsupported characters",
        ));
    }
    let mut args = vec![
        "-F".into(),
        "none".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-o".into(),
        "IdentityAgent=none".into(),
        "-o".into(),
        "PreferredAuthentications=publickey".into(),
        "-o".into(),
        "PubkeyAuthentication=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=yes".into(),
        "-o".into(),
        format!("UserKnownHostsFile={}", known_hosts.display()).into(),
        "-o".into(),
        "GlobalKnownHostsFile=none".into(),
        "-o".into(),
        "ForwardAgent=no".into(),
        "-o".into(),
        "ClearAllForwardings=yes".into(),
        "-o".into(),
        "PermitLocalCommand=no".into(),
        "-i".into(),
        identity.into(),
        "-p".into(),
        status.port.to_string().into(),
        format!("{username}@{}", status.host).into(),
    ];
    if let Some(command) = command {
        args.push(command.into());
    }
    Ok(args)
}
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn command_result(output: Output) -> SshCommandResult {
    SshCommandResult {
        exit_code: output.status.code(),
        stdout: output.stdout,
        stderr: output.stderr,
    }
}
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64
}
fn io_error(action: &'static str, path: &Path, source: io::Error) -> PlatformAccessError {
    PlatformAccessError::Io {
        action,
        path: path.to_path_buf(),
        source,
    }
}
fn atomic_private_write(path: &Path, bytes: &[u8]) -> Result<(), PlatformAccessError> {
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
        .map_err(|source| io_error("create protected SSH state", &temporary, source))?;
    if let Err(source) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(io_error("write protected SSH state", &temporary, source));
    }
    set_private_permissions(&temporary, false)?;
    if path.exists() {
        fs::remove_file(path)
            .map_err(|source| io_error("replace protected SSH state", path, source))?;
    }
    fs::rename(&temporary, path).map_err(|source| {
        let _ = fs::remove_file(&temporary);
        io_error("activate protected SSH state", path, source)
    })
}
fn validate_ssh_state_path(path: &Path, directory: bool) -> Result<bool, PlatformAccessError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if !metadata.file_type().is_symlink()
                && if directory {
                    metadata.is_dir()
                } else {
                    metadata.is_file()
                } =>
        {
            Ok(true)
        }
        Ok(_) => Err(io_error(
            "validate SSH state path",
            path,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file or directory",
            ),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error("inspect SSH state path", path, source)),
    }
}

fn set_private_permissions(path: &Path, directory: bool) -> Result<(), PlatformAccessError> {
    if !validate_ssh_state_path(path, directory)? {
        return Err(io_error(
            "protect SSH state",
            path,
            io::Error::new(io::ErrorKind::NotFound, "SSH state path does not exist"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if directory { 0o700 } else { 0o600 }),
        )
        .map_err(|source| io_error("protect SSH state", path, source))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        apply_windows_private_acl(path, directory)
    }
}

#[cfg(any(windows, test))]
fn private_windows_acl_sddl(user_sid: &str, directory: bool) -> String {
    let inheritance = if directory { "OICI" } else { "" };
    format!("D:P(A;{inheritance};FA;;;SY)(A;{inheritance};FA;;;{user_sid})")
}

#[cfg(windows)]
fn create_private_windows_directory(path: &Path) -> Result<(), PlatformAccessError> {
    use std::{mem::size_of, os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, LocalFree},
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::CreateDirectoryW,
    };

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|source| io_error("create SSH access parent directory", parent, source))?;
    }
    let sid = current_windows_user_sid()?;
    let sddl: Vec<u16> = private_windows_acl_sddl(&sid, true)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io_error(
            "build private Windows ACL",
            path,
            io::Error::last_os_error(),
        ));
    }

    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let path_wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let created = unsafe { CreateDirectoryW(path_wide.as_ptr(), &mut attributes) };
    let error = if created == 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    unsafe { LocalFree(descriptor) };

    if let Some(error) = error {
        if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32)
            && error.raw_os_error() != Some(ERROR_FILE_EXISTS as i32)
        {
            return Err(io_error("create SSH access directory", path, error));
        }
        set_private_permissions(path, true)?;
    } else if !validate_ssh_state_path(path, true)? {
        return Err(io_error(
            "validate SSH access directory",
            path,
            io::Error::new(io::ErrorKind::NotFound, "created directory disappeared"),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn apply_windows_private_acl(path: &Path, directory: bool) -> Result<(), PlatformAccessError> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
        Security::{DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION},
    };

    let sid = current_windows_user_sid()?;
    let sddl: Vec<u16> = private_windows_acl_sddl(&sid, directory)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io_error(
            "build private Windows ACL",
            path,
            io::Error::last_os_error(),
        ));
    }

    let path_wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let security_information = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    let applied = unsafe {
        windows_sys::Win32::Security::SetFileSecurityW(
            path_wide.as_ptr(),
            security_information,
            descriptor,
        )
    };
    unsafe { LocalFree(descriptor) };
    if applied == 0 {
        return Err(io_error(
            "protect Windows SSH state",
            path,
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn current_windows_user_sid() -> Result<String, PlatformAccessError> {
    use std::{mem::size_of, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, LocalFree},
        Security::Authorization::ConvertSidToStringSidW,
        Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(PlatformAccessError::Io {
            action: "read current Windows account",
            path: PathBuf::new(),
            source: io::Error::last_os_error(),
        });
    }
    let result = (|| {
        let mut required = 0_u32;
        unsafe {
            GetTokenInformation(token, TokenUser, null_mut(), 0, &mut required);
        }
        if required < size_of::<TOKEN_USER>() as u32 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0_usize; (required as usize).div_ceil(size_of::<usize>())];
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                storage.as_mut_ptr().cast(),
                required,
                &mut required,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let token_user = storage.as_ptr().cast::<TOKEN_USER>();
        let sid = unsafe { (*token_user).User.Sid };
        if sid.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "current token has no user SID",
            ));
        }
        let mut sid_text = null_mut();
        if unsafe { ConvertSidToStringSidW(sid, &mut sid_text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = unsafe { (0..).take_while(|index| *sid_text.add(*index) != 0).count() };
        let result = String::from_utf16(unsafe { std::slice::from_raw_parts(sid_text, length) })
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
        unsafe { LocalFree(sid_text.cast()) };
        result
    })();
    unsafe { CloseHandle(token) };
    result.map_err(|source| PlatformAccessError::Io {
        action: "read current Windows account",
        path: PathBuf::new(),
        source,
    })
}

/// Error from requester-side Platform SSH operations.
#[derive(Debug)]
pub enum PlatformAccessError {
    /// Vapor installation could not be discovered.
    Installation(vapor_core::InstallationError),
    /// OpenSSH provider failed.
    OpenSsh(OpenSshError),
    /// HTTP client or response JSON failed.
    Network(reqwest::Error),
    /// Local JSON file failed to parse or serialize.
    Json(serde_json::Error),
    /// HTTP operation failed.
    HttpStatus {
        action: &'static str,
        status: u16,
        detail: String,
    },
    /// HTTP endpoint response did not satisfy its protocol contract.
    InvalidResponse(&'static str),
    /// Request inputs are invalid.
    InvalidRequest(&'static str),
    /// Platform origin is invalid.
    InvalidOrigin,
    /// OS secure random source failed.
    Randomness,
    /// Request identifier is malformed.
    InvalidRequestId,
    /// Stored local status proof is invalid.
    InvalidLocalProof,
    /// Stored SSH key pair is incomplete.
    IncompleteKeyPair,
    /// Stored SSH public key does not match the private key.
    KeyPairMismatch,
    /// Request has not been approved and is currently active.
    GrantNotActive,
    /// Explicit HTTPS host-key trust has not been recorded.
    HostKeyNotTrusted,
    /// The fingerprint confirmed by the user does not match HTTPS metadata.
    FingerprintMismatch { expected: String, actual: String },
    /// Remote command was empty.
    EmptyCommand,
    /// Remote command argument could not be represented as UTF-8.
    NonUnicodeCommand,
    /// Filesystem operation failed.
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}
impl std::fmt::Display for PlatformAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Platform SSH access error: {self:?}")
    }
}
impl std::error::Error for PlatformAccessError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_secret_acl_is_protected_and_limited_to_user_and_system() {
        assert_eq!(
            private_windows_acl_sddl("S-1-5-21-100-200-300-1001", true),
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;S-1-5-21-100-200-300-1001)"
        );
        assert_eq!(
            private_windows_acl_sddl("S-1-5-21-100-200-300-1001", false),
            "D:P(A;;FA;;;SY)(A;;FA;;;S-1-5-21-100-200-300-1001)"
        );
    }

    #[test]
    fn request_policy_rejects_empty_purpose_and_mixed_host_admin() {
        assert!(
            validate_request(&SshAccessRequest {
                purpose: " ".into(),
                duration_hours: 1,
                capabilities: vec!["vapor_deploy".into()]
            })
            .is_err()
        );
        assert!(
            validate_request(&SshAccessRequest {
                purpose: "inspect".into(),
                duration_hours: 1,
                capabilities: vec!["host_admin".into(), "vapor_deploy".into()]
            })
            .is_err()
        );
    }
    #[test]
    fn shell_arguments_are_quoted_as_single_posix_words() {
        assert_eq!(shell_quote("a'b; rm -rf /"), "'a'\\''b; rm -rf /'");
    }
    #[test]
    fn request_ids_are_uuid_shaped_before_path_use() {
        assert!(validate_request_id("d9e256e7-8bbe-4c7e-be5d-2d11b5e2e190").is_ok());
        assert!(validate_request_id("../../escape").is_err());
        assert_eq!(
            request_status_url(
                "https://vapor.example",
                "d9e256e7-8bbe-4c7e-be5d-2d11b5e2e190"
            )
            .unwrap(),
            "https://vapor.example/api/ssh-access/requests/d9e256e7-8bbe-4c7e-be5d-2d11b5e2e190"
        );
        assert!(request_status_url("https://vapor.example", "../../escape").is_err());
    }

    #[test]
    fn public_key_must_match_private_key_derived_line() {
        assert!(same_public_key(
            "ssh-ed25519 AAAA key-comment\n",
            "ssh-ed25519 AAAA different-comment"
        ));
        assert!(!same_public_key("ssh-ed25519 AAAA", "ssh-ed25519 BBBB"));
        assert!(!same_public_key("ssh-ed25519", "ssh-ed25519"));
    }

    #[test]
    fn ssh_invocation_disables_ambient_config_and_agent_forwarding() {
        let status = SshRequestStatus {
            id: "d9e256e7-8bbe-4c7e-be5d-2d11b5e2e190".into(),
            fingerprint: "SHA256:test".into(),
            requested_capabilities: vec![],
            granted_capabilities: vec![],
            status: "active".into(),
            detail: None,
            username: Some("vpssh_d9e256e7".into()),
            host: "vapor.example.org".into(),
            port: 2222,
            expires_at_unix: Some(i64::MAX),
            version: 1,
        };
        let args = ssh_arguments(
            &status,
            PathBuf::from("/user/vapor/id"),
            PathBuf::from("/user/vapor/known_hosts"),
            None,
        )
        .unwrap();
        let args = args
            .iter()
            .map(|value| value.to_string_lossy())
            .collect::<Vec<_>>();
        for expected in [
            "none",
            "IdentityAgent=none",
            "IdentitiesOnly=yes",
            "StrictHostKeyChecking=yes",
            "ForwardAgent=no",
            "ClearAllForwardings=yes",
            "-i",
            "-p",
            "2222",
        ] {
            assert!(
                args.iter().any(|actual| actual == expected),
                "missing SSH option {expected}"
            );
        }
        assert!(
            args.iter()
                .any(|value| value == "UserKnownHostsFile=/user/vapor/known_hosts")
        );
    }

    #[cfg(unix)]
    #[test]
    fn status_proof_rejects_symlinked_state_files() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "vapor-platform-access-symlink-test-{}",
            std::process::id()
        ));
        let access = PlatformAccess::new(root.join("userdata")).unwrap();
        access.ensure_private_directory().unwrap();
        let id = "d9e256e7-8bbe-4c7e-be5d-2d11b5e2e190";
        let outside = root.join("outside.json");
        fs::write(&outside, br#"{"id":"d9e256e7-8bbe-4c7e-be5d-2d11b5e2e190","status_token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#).unwrap();
        symlink(&outside, access.proof_path(id)).unwrap();

        assert!(matches!(
            access.read_proof(id),
            Err(PlatformAccessError::Io { source, .. }) if source.kind() == io::ErrorKind::InvalidInput
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn status_proof_is_persisted_under_vapor_root_with_private_mode() {
        let root =
            std::env::temp_dir().join(format!("vapor-platform-access-test-{}", std::process::id()));
        let access = PlatformAccess::new(root.join("userdata")).unwrap();
        access.ensure_private_directory().unwrap();
        let proof = LocalRequestProof {
            id: "d9e256e7-8bbe-4c7e-be5d-2d11b5e2e190".into(),
            status_token: "a".repeat(64),
        };
        access.persist_proof(&proof).unwrap();
        assert_eq!(
            access.read_proof(&proof.id).unwrap().status_token,
            proof.status_token
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&access.root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(access.proof_path(&proof.id))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let _ = fs::remove_dir_all(root);
    }
}

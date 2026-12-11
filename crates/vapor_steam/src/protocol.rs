use serde::{Deserialize, Serialize};

use super::{WorkshopPage, WorkshopSubscription};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRequest {
    pub version: u16,
    pub operation: ProviderOperation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", content = "arguments", rename_all = "snake_case")]
pub enum ProviderOperation {
    SearchWorkshop {
        app_id: u32,
        query: String,
        page: u32,
        content_kind: Option<String>,
        required_tags: Vec<String>,
    },
    ListSubscriptions {
        app_id: u32,
    },
    Subscribe {
        app_id: u32,
        published_file_ids: Vec<u64>,
    },
    Unsubscribe {
        app_id: u32,
        published_file_ids: Vec<u64>,
    },
    DeleteItem {
        app_id: u32,
        published_file_id: u64,
    },
    DownloadWorkshopItems {
        app_id: u32,
        published_file_ids: Vec<u64>,
        refresh: bool,
        stage_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderResponse {
    pub version: u16,
    pub result: Result<ProviderResult, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ProviderResult {
    Unit,
    Search(WorkshopPage),
    Subscriptions(Vec<WorkshopSubscription>),
    Downloaded(DownloadedWorkshopItems),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadedWorkshopItems {
    pub stage_id: String,
    pub items: Vec<DownloadedWorkshopItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadedWorkshopItem {
    pub published_file_id: u64,
    pub relative_path: String,
}

pub fn encode_request(request: &ProviderRequest) -> Result<Vec<u8>, String> {
    if request.version != PROTOCOL_VERSION {
        return Err(format!(
            "unsupported Steam provider request protocol version {}",
            request.version
        ));
    }
    encode_bounded(request, "provider request")
}

pub fn decode_request(bytes: &[u8]) -> Result<ProviderRequest, String> {
    let request: ProviderRequest = decode_bounded(bytes, "provider request")?;
    require_version(request.version, "provider request")?;
    Ok(request)
}

pub fn encode_response(response: &ProviderResponse) -> Result<Vec<u8>, String> {
    if response.version != PROTOCOL_VERSION {
        return Err(format!(
            "unsupported Steam provider protocol version {}",
            response.version
        ));
    }
    encode_bounded(response, "provider response")
}

pub fn decode_response(bytes: &[u8]) -> Result<ProviderResponse, String> {
    let response: ProviderResponse = decode_bounded(bytes, "provider response")?;
    require_version(response.version, "provider response")?;
    Ok(response)
}

fn encode_bounded<T: Serialize>(value: &T, label: &str) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| format!("could not encode Steam {label}: {error}"))?;
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(format!("Steam {label} exceeds the message size limit"));
    }
    Ok(bytes)
}

fn decode_bounded<T: for<'de> Deserialize<'de>>(bytes: &[u8], label: &str) -> Result<T, String> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(format!("Steam {label} exceeds the message size limit"));
    }
    serde_json::from_slice(bytes).map_err(|error| format!("invalid Steam {label}: {error}"))
}

fn require_version(version: u16, label: &str) -> Result<(), String> {
    if version == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(format!(
            "unsupported Steam {label} protocol version {version}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trips_with_versioned_operation() {
        let request = ProviderRequest {
            version: PROTOCOL_VERSION,
            operation: ProviderOperation::SearchWorkshop {
                app_id: 123,
                query: "engine".to_owned(),
                page: 2,
                content_kind: Some("game".to_owned()),
                required_tags: vec!["puzzle".to_owned()],
            },
        };

        let encoded = encode_request(&request).unwrap();
        assert_eq!(decode_request(&encoded).unwrap(), request);
    }

    #[test]
    fn rejects_unknown_request_protocol_version() {
        let error = decode_request(br#"{"version":2,"operation":{"operation":"list_subscriptions","arguments":{"app_id":1}}}"#)
            .unwrap_err();

        assert!(error.contains("unsupported Steam provider request protocol version 2"));
        let error = encode_request(&ProviderRequest {
            version: 2,
            operation: ProviderOperation::ListSubscriptions { app_id: 1 },
        })
        .unwrap_err();
        assert!(error.contains("unsupported Steam provider request protocol version 2"));
    }

    #[test]
    fn rejects_malformed_and_oversized_requests() {
        assert!(
            decode_request(b"{")
                .unwrap_err()
                .contains("invalid Steam provider request")
        );
        let oversized = vec![b' '; MAX_MESSAGE_BYTES + 1];
        assert!(
            encode_request(&ProviderRequest {
                version: PROTOCOL_VERSION,
                operation: ProviderOperation::SearchWorkshop {
                    app_id: 1,
                    query: String::from_utf8(oversized).unwrap(),
                    page: 1,
                    content_kind: None,
                    required_tags: Vec::new(),
                },
            })
            .unwrap_err()
            .contains("exceeds the message size limit")
        );
    }

    #[test]
    fn response_round_trips_owned_errors() {
        let response = ProviderResponse {
            version: PROTOCOL_VERSION,
            result: Err("Steam client is not running".to_owned()),
        };

        let encoded = encode_response(&response).unwrap();
        assert_eq!(decode_response(&encoded).unwrap(), response);
    }
}

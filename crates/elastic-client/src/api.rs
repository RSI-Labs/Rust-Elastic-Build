use std::time::Duration;

use elastic_core::{
    ActionCompleteRequest, ActionInfo, AddDependencyRequest, AddDependencyResponse, ApiErrorBody,
    ArtifactDetail, ArtifactInfo, ArtifactLocation, BuildProfile, CacheEntryQuery,
    CacheLookupRequest, ClientInfo, DependencyRefInfo, GcReport, LocationValidation,
    MonitorSnapshot, PackageInfo, PinRequest, PinResponse, RegisterClientRequest,
    RemoveDependencyResponse, ReportLocationsRequest, ScanResult, SubmitActionRequest,
    SubmitActionResponse, Target, WorkerArtifactUploadResponse, WorkerInfo,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct ClientError {
    pub status: Option<u16>,
    pub code: Option<String>,
    pub message: String,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.code, self.status) {
            (Some(code), Some(status)) => write!(formatter, "{code} ({status}): {}", self.message),
            (Some(code), None) => write!(formatter, "{code}: {}", self.message),
            (None, Some(status)) => write!(formatter, "HTTP {status}: {}", self.message),
            (None, None) => formatter.write_str(&self.message),
        }
    }
}

impl std::error::Error for ClientError {}

#[derive(Clone)]
pub struct ApiClient {
    base: String,
    http: reqwest::Client,
}

impl ApiClient {
    pub fn new(server: impl Into<String>) -> Self {
        let base = server.into().trim_end_matches('/').to_string();
        Self {
            base,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{}{}", self.base, path)
        }
    }

    async fn parse<T: DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, ClientError> {
        let status = response.status();
        let text = response.text().await.map_err(|err| ClientError {
            status: Some(status.as_u16()),
            code: None,
            message: err.to_string(),
        })?;
        if !status.is_success() {
            let body: Option<ApiErrorBody> = serde_json::from_str(&text).ok();
            return Err(ClientError {
                status: Some(status.as_u16()),
                code: body.as_ref().and_then(|body| body.code.clone()),
                message: body
                    .map(|body| body.error)
                    .unwrap_or_else(|| text.chars().take(500).collect()),
            });
        }
        if text.is_empty() {
            return serde_json::from_str("null").map_err(|err| ClientError {
                status: Some(status.as_u16()),
                code: None,
                message: err.to_string(),
            });
        }
        serde_json::from_str(&text).map_err(|err| ClientError {
            status: Some(status.as_u16()),
            code: Some("decode".into()),
            message: err.to_string(),
        })
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&impl serde::Serialize>,
    ) -> Result<T, ClientError> {
        let mut request = self.http.request(method, self.url(path));
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|err| ClientError {
            status: None,
            code: Some("network".into()),
            message: err.to_string(),
        })?;
        self.parse(response).await
    }

    async fn raw_json<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Vec<u8>,
    ) -> Result<T, ClientError> {
        let response = self
            .http
            .request(method, self.url(path))
            .body(body)
            .send()
            .await
            .map_err(|err| ClientError {
                status: None,
                code: Some("network".into()),
                message: err.to_string(),
            })?;
        self.parse(response).await
    }

    async fn raw(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, ClientError> {
        let mut request = self.http.request(method, self.url(path));
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().await.map_err(|err| ClientError {
            status: None,
            code: Some("network".into()),
            message: err.to_string(),
        })?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| ClientError {
            status: Some(status.as_u16()),
            code: None,
            message: err.to_string(),
        })?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&bytes);
            let body: Option<ApiErrorBody> = serde_json::from_str(&text).ok();
            return Err(ClientError {
                status: Some(status.as_u16()),
                code: body.as_ref().and_then(|body| body.code.clone()),
                message: body
                    .map(|body| body.error)
                    .unwrap_or_else(|| text.chars().take(500).collect()),
            });
        }
        Ok(bytes.to_vec())
    }

    pub async fn health(&self) -> Result<Value, ClientError> {
        self.json(reqwest::Method::GET, "/health", None::<&Value>)
            .await
    }

    pub async fn register(
        &self,
        request: &RegisterClientRequest,
    ) -> Result<ClientInfo, ClientError> {
        self.json(reqwest::Method::POST, "/api/v1/clients", Some(request))
            .await
    }

    pub async fn heartbeat(&self, client_id: &str) -> Result<ClientInfo, ClientError> {
        self.json(
            reqwest::Method::POST,
            &format!("/api/v1/clients/{}/heartbeat", encode(client_id)),
            None::<&Value>,
        )
        .await
    }

    pub async fn destroy_client(&self, client_id: &str) -> Result<Value, ClientError> {
        self.json(
            reqwest::Method::DELETE,
            &format!("/api/v1/clients/{}", encode(client_id)),
            None::<&Value>,
        )
        .await
    }

    pub async fn scan(&self, client_id: &str) -> Result<ScanResult, ClientError> {
        self.json(
            reqwest::Method::POST,
            &format!("/api/v1/clients/{}/scan", encode(client_id)),
            Some(&serde_json::json!({})),
        )
        .await
    }

    pub async fn publish_package(
        &self,
        name: &str,
        version: &str,
        archive: Vec<u8>,
    ) -> Result<PackageInfo, ClientError> {
        self.raw_json(
            reqwest::Method::PUT,
            &format!(
                "/api/v1/packages?name={}&version={}",
                encode(name),
                encode(version)
            ),
            archive,
        )
        .await
    }

    pub async fn package_source(&self, name: &str, version: &str) -> Result<Vec<u8>, ClientError> {
        self.raw(
            reqwest::Method::GET,
            &format!(
                "/api/v1/packages/{}/{}/source",
                encode(name),
                encode(version)
            ),
            None,
        )
        .await
    }

    pub async fn build_package(
        &self,
        name: &str,
        version: &str,
        profile: BuildProfile,
        optimization: u8,
        target: &Target,
    ) -> Result<Value, ClientError> {
        self.json(
            reqwest::Method::POST,
            &format!(
                "/api/v1/packages/{}/{}/build?profile={}&optimization={}&os={}&arch={}&compiler_version={}",
                encode(name),
                encode(version),
                profile.as_str(),
                optimization,
                encode(&target.os),
                encode(&target.arch),
                encode(&target.compiler_version)
            ),
            Some(&serde_json::json!({})),
        )
        .await
    }

    pub async fn add_dependency(
        &self,
        client_id: &str,
        request: &AddDependencyRequest,
    ) -> Result<AddDependencyResponse, ClientError> {
        self.json(
            reqwest::Method::POST,
            &format!("/api/v1/clients/{}/dependencies", encode(client_id)),
            Some(request),
        )
        .await
    }

    pub async fn remove_dependency(
        &self,
        client_id: &str,
        name: &str,
        version: &str,
    ) -> Result<RemoveDependencyResponse, ClientError> {
        self.json(
            reqwest::Method::DELETE,
            &format!(
                "/api/v1/clients/{}/dependencies/{}/{}",
                encode(client_id),
                encode(name),
                encode(version)
            ),
            None::<&Value>,
        )
        .await
    }

    pub async fn list_dependencies(
        &self,
        client_id: &str,
    ) -> Result<Vec<DependencyRefInfo>, ClientError> {
        let value: Value = self
            .json(
                reqwest::Method::GET,
                &format!("/api/v1/clients/{}/dependencies", encode(client_id)),
                None::<&Value>,
            )
            .await?;
        Ok(serde_json::from_value(value["dependencies"].clone()).unwrap_or_default())
    }

    pub async fn get_artifact(&self, artifact_id: &str) -> Result<ArtifactInfo, ClientError> {
        self.json(
            reqwest::Method::GET,
            &format!("/api/v1/artifacts/{}", encode(artifact_id)),
            None::<&Value>,
        )
        .await
    }

    pub async fn download_artifact(&self, artifact_id: &str) -> Result<Vec<u8>, ClientError> {
        self.raw(
            reqwest::Method::GET,
            &format!("/api/v1/artifacts/{}/download", encode(artifact_id)),
            None,
        )
        .await
    }

    pub async fn artifact_detail(&self, artifact_id: &str) -> Result<ArtifactDetail, ClientError> {
        self.json(
            reqwest::Method::GET,
            &format!("/api/v1/artifacts/{}/detail", encode(artifact_id)),
            None::<&Value>,
        )
        .await
    }

    pub async fn submit_action(
        &self,
        request: &SubmitActionRequest,
    ) -> Result<SubmitActionResponse, ClientError> {
        self.json(reqwest::Method::POST, "/api/v1/actions", Some(request))
            .await
    }

    pub async fn get_action(&self, action_id: &str) -> Result<ActionInfo, ClientError> {
        self.json(
            reqwest::Method::GET,
            &format!("/api/v1/actions/{}", encode(action_id)),
            None::<&Value>,
        )
        .await
    }

    pub async fn cache_lookup(
        &self,
        request: &CacheLookupRequest,
    ) -> Result<ArtifactInfo, ClientError> {
        let value: Value = self
            .json(reqwest::Method::POST, "/api/v1/cache/lookup", Some(request))
            .await?;
        serde_json::from_value(value["artifact"].clone()).map_err(|err| ClientError {
            status: None,
            code: Some("decode".into()),
            message: err.to_string(),
        })
    }

    pub async fn cache_store(
        &self,
        query: &CacheEntryQuery,
        bytes: Vec<u8>,
    ) -> Result<ArtifactInfo, ClientError> {
        let mut query_string = format!(
            "unit={}&namespace={}&hash={}&optimization={}",
            query.unit.as_str(),
            encode(&query.namespace),
            encode(&query.hash),
            query.optimization.unwrap_or(3)
        );
        if let Some(profile) = query.profile {
            query_string.push_str(&format!("&profile={}", profile.as_str()));
        }
        if let Some(os) = &query.os {
            query_string.push_str(&format!("&os={}", encode(os)));
        }
        if let Some(arch) = &query.arch {
            query_string.push_str(&format!("&arch={}", encode(arch)));
        }
        if let Some(compiler) = &query.compiler_version {
            query_string.push_str(&format!("&compiler_version={}", encode(compiler)));
        }
        if let Some(cost) = query.rebuild_cost_ms {
            query_string.push_str(&format!("&rebuild_cost_ms={cost}"));
        }
        if let Some(client_id) = &query.client_id {
            query_string.push_str(&format!("&client_id={}", encode(client_id)));
        }
        self.raw_json(
            reqwest::Method::PUT,
            &format!("/api/v1/cache/entries?{query_string}"),
            bytes,
        )
        .await
    }

    pub async fn report_locations(
        &self,
        artifact_id: &str,
        request: &ReportLocationsRequest,
    ) -> Result<Vec<ArtifactLocation>, ClientError> {
        let value: Value = self
            .json(
                reqwest::Method::PUT,
                &format!("/api/v1/artifacts/{}/locations", encode(artifact_id)),
                Some(request),
            )
            .await?;
        Ok(serde_json::from_value(value["locations"].clone()).unwrap_or_default())
    }

    pub async fn list_locations(
        &self,
        artifact_id: &str,
    ) -> Result<Vec<ArtifactLocation>, ClientError> {
        let value: Value = self
            .json(
                reqwest::Method::GET,
                &format!("/api/v1/artifacts/{}/locations", encode(artifact_id)),
                None::<&Value>,
            )
            .await?;
        Ok(serde_json::from_value(value["locations"].clone()).unwrap_or_default())
    }

    pub async fn validate_locations(
        &self,
        artifact_id: &str,
    ) -> Result<LocationValidation, ClientError> {
        self.json(
            reqwest::Method::POST,
            &format!(
                "/api/v1/artifacts/{}/locations/validate",
                encode(artifact_id)
            ),
            Some(&serde_json::json!({})),
        )
        .await
    }

    pub async fn remove_locations(
        &self,
        artifact_id: &str,
        client_id: &str,
    ) -> Result<usize, ClientError> {
        let value: Value = self
            .json(
                reqwest::Method::DELETE,
                &format!(
                    "/api/v1/artifacts/{}/locations/{}",
                    encode(artifact_id),
                    encode(client_id)
                ),
                None::<&Value>,
            )
            .await?;
        Ok(value["removed"].as_u64().unwrap_or(0) as usize)
    }

    pub async fn pin(
        &self,
        artifact_id: &str,
        client_id: &str,
    ) -> Result<PinResponse, ClientError> {
        self.json(
            reqwest::Method::POST,
            &format!("/api/v1/artifacts/{}/pin", encode(artifact_id)),
            Some(&PinRequest {
                artifact_id: artifact_id.to_string(),
                client_id: client_id.to_string(),
            }),
        )
        .await
    }

    pub async fn unpin(
        &self,
        artifact_id: &str,
        client_id: &str,
    ) -> Result<PinResponse, ClientError> {
        self.json(
            reqwest::Method::DELETE,
            &format!(
                "/api/v1/artifacts/{}/pin/{}",
                encode(artifact_id),
                encode(client_id)
            ),
            None::<&Value>,
        )
        .await
    }

    pub async fn gc(&self, reason: &str) -> Result<GcReport, ClientError> {
        self.json(
            reqwest::Method::POST,
            "/api/v1/gc",
            Some(&serde_json::json!({ "reason": reason })),
        )
        .await
    }

    pub async fn monitor(&self) -> Result<MonitorSnapshot, ClientError> {
        self.json(reqwest::Method::GET, "/api/v1/monitor", None::<&Value>)
            .await
    }

    pub async fn list_workers(&self) -> Result<Vec<WorkerInfo>, ClientError> {
        let value: Value = self
            .json(reqwest::Method::GET, "/api/v1/workers", None::<&Value>)
            .await?;
        Ok(serde_json::from_value(value["workers"].clone()).unwrap_or_default())
    }

    pub async fn complete_worker_action(
        &self,
        worker_id: &str,
        action_id: &str,
        request: &ActionCompleteRequest,
    ) -> Result<ActionInfo, ClientError> {
        self.json(
            reqwest::Method::POST,
            &format!(
                "/api/v1/workers/{}/actions/{}/complete",
                encode(worker_id),
                encode(action_id)
            ),
            Some(request),
        )
        .await
    }

    pub async fn upload_worker_artifact(
        &self,
        worker_id: &str,
        action_id: &str,
        bytes: Vec<u8>,
    ) -> Result<WorkerArtifactUploadResponse, ClientError> {
        self.raw_json(
            reqwest::Method::PUT,
            &format!(
                "/api/v1/workers/{}/actions/{}/artifact",
                encode(worker_id),
                encode(action_id)
            ),
            bytes,
        )
        .await
    }
}

pub fn encode(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

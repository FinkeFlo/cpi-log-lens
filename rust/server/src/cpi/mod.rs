//! SAP Cloud Integration API access (`backend/app/cpi/`): the client, readable errors and the fake server the demo
//! tenant talks to.

pub mod client;
pub mod errors;
pub mod fake;

use crate::repo::tenants::Tenant;
use client::{ClientOptions, CpiClient};
use errors::CpiError;
use fake::FakeCpi;
use tokio::sync::OnceCell;

/// A tenant whose URLs use this scheme imports the bundled sample logs from the fake CPI server, so new users can try
/// the app without credentials.
pub const DEMO_URL: &str = "demo://";

pub fn is_demo(api_url: &str) -> bool {
    api_url.starts_with(DEMO_URL)
}

/// Where the clients of the tenants come from. The fake server for the demo is started when it is first needed and
/// stops with the app.
#[derive(Debug)]
pub struct CpiAccess {
    mock: bool,
    sample: OnceCell<FakeCpi>,
}

impl CpiAccess {
    /// With `mock` (the `MOCK` setting) every tenant talks to the fake server.
    pub fn new(mock: bool) -> Self {
        Self { mock, sample: OnceCell::new() }
    }

    /// The client for a tenant: the real CPI API, or the fake one with the sample logs for the demo tenant and in
    /// MOCK mode. `options` replace the defaults (the connection test is quicker than a download).
    pub async fn client_for(&self, tenant: &Tenant, options: ClientOptions) -> Result<CpiClient, CpiError> {
        if !(self.mock || is_demo(&tenant.api_url)) {
            return CpiClient::new(
                &tenant.api_url,
                &tenant.oauth_url,
                &tenant.client_id,
                &tenant.client_secret,
                options,
            );
        }
        let sample = self
            .sample
            .get_or_try_init(FakeCpi::with_sample)
            .await
            .map_err(|e| CpiError::Local(format!("cannot start the sample CPI server: {e}")))?;
        // The sample server is on this machine: the proxy settings of the system do not apply to it.
        CpiClient::new(sample.url(), &sample.oauth_url(), "demo", "demo", ClientOptions { proxy: false, ..options })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant(api_url: &str) -> Tenant {
        Tenant {
            id: "t".into(),
            name: "T".into(),
            api_url: api_url.into(),
            oauth_url: format!("{api_url}/oauth/token"),
            client_id: "client".into(),
            client_secret: "secret".into(),
            created_at: None,
        }
    }

    async fn trace_files(client: &CpiClient) -> Vec<String> {
        client.list_files("trace").await.unwrap().into_iter().map(|f| f.name).collect()
    }

    #[test]
    fn only_the_demo_scheme_makes_a_demo_tenant() {
        assert!(is_demo("demo://sample"));
        for url in ["https://demo.example.com", "http://demo://", "DEMO://sample", ""] {
            assert!(!is_demo(url), "{url}");
        }
    }

    #[tokio::test]
    async fn the_demo_tenant_talks_to_the_sample_server_with_its_own_credentials() {
        let access = CpiAccess::new(false);
        let mut client = access.client_for(&tenant("demo://sample"), ClientOptions::default()).await.unwrap();
        assert!(client.api_url.starts_with("http://127.0.0.1:"), "{}", client.api_url);
        assert_eq!(client.get_token(true).await.unwrap(), "fake-token");
        assert_eq!(trace_files(&client).await, ["trace_sample.log"]);
    }

    #[tokio::test]
    async fn the_sample_server_is_started_once() {
        let access = CpiAccess::new(false);
        let first = access.client_for(&tenant("demo://sample"), ClientOptions::default()).await.unwrap();
        let second = access.client_for(&tenant("demo://other"), ClientOptions::default()).await.unwrap();
        assert_eq!(first.api_url, second.api_url);
    }

    #[tokio::test]
    async fn a_regular_tenant_keeps_its_own_urls_and_the_options() {
        let fake = FakeCpi::start().await.unwrap();
        fake.add("own.log", fake::FakeFile::lines(&["one".to_owned()]));
        let access = CpiAccess::new(false);
        let options = ClientOptions { retry_backoff: std::time::Duration::ZERO, ..ClientOptions::default() };
        let mut client = access.client_for(&tenant(fake.url()), options).await.unwrap();
        assert_eq!((client.api_url.as_str(), client.oauth_url.as_str()), (fake.url(), fake.oauth_url().as_str()));
        client.get_token(true).await.unwrap();
        assert_eq!(trace_files(&client).await, ["own.log"]);
        assert!(access.sample.get().is_none(), "the sample server is not needed for it");
    }

    #[tokio::test]
    async fn in_mock_mode_every_tenant_gets_the_sample_logs() {
        let access = CpiAccess::new(true);
        let mut client = access.client_for(&tenant("https://cpi.example.com"), ClientOptions::default()).await.unwrap();
        client.get_token(true).await.unwrap();
        assert_eq!(trace_files(&client).await, ["trace_sample.log"]);
    }
}

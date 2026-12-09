//! Scheduled maintenance regression test through the payments API.
//!
//! The merchant's profile default order is PhonyPay then FauxPay. A confirmed card payment that
//! allows only PhonyPay, while PhonyPay's merchant connector account is in maintenance, must fail
//! with `IR_39` before either connector is called.
//!
//! The app runs on `StorageImpl::Mock` like the other API tests in this directory, so it needs a
//! local Redis. Connector calls go to a recording API client instead of the network.

#![cfg(all(feature = "v1", feature = "dummy_connector"))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use actix_http::{body::MessageBody, Request};
use actix_web::{
    dev::{Service, ServiceResponse},
    http::StatusCode,
    test::{self, TestRequest},
};
use common_enums::ApiClientError;
use common_utils::{
    consts::X_CONNECTOR_NAME, errors::CustomResult, request::Request as ConnectorRequest,
};
use http::Method;
use hyperswitch_interfaces::api_client::{ApiClient, ApiClientWrapper, RequestBuilder};
use hyperswitch_masking::{Maskable, PeekInterface, Secret};
use router::{configs::settings::Settings, db::StorageImpl, routes::AppState};
use router_env::RequestId;
use serde_json::{json, Value};
use tokio::sync::oneshot;

const ADMIN_API_KEY: &str = "test_admin";
const PHONYPAY: &str = "phonypay";
const FAUXPAY: &str = "fauxpay";
/// Covers any time the test runs, so PhonyPay is in maintenance.
const ACTIVE_WINDOW: (&str, &str) = ("2000-01-01T00:00:00Z", "2100-01-01T00:00:00Z");
/// Already over, so PhonyPay is available.
const PAST_WINDOW: (&str, &str) = ("2000-01-01T00:00:00Z", "2000-01-02T00:00:00Z");

/// Records which connector each outbound connector request was for, then fails the request the
/// way `services::MockApiClient` does. `call_connector_api` tags every connector request with
/// the `x-connector` header, so the count is per connector.
#[derive(Clone, Default)]
struct RecordingApiClient {
    connector_calls: Arc<Mutex<Vec<String>>>,
}

impl RecordingApiClient {
    fn calls_to(&self, connector: &str) -> usize {
        self.connector_calls
            .lock()
            .expect("connector call log")
            .iter()
            .filter(|called| called.as_str() == connector)
            .count()
    }
}

#[async_trait::async_trait]
impl ApiClient for RecordingApiClient {
    fn request(
        &self,
        _method: Method,
        _url: String,
    ) -> CustomResult<Box<dyn RequestBuilder>, ApiClientError> {
        Err(ApiClientError::UnexpectedState.into())
    }

    fn request_with_certificate(
        &self,
        _method: Method,
        _url: String,
        _certificate: Option<Secret<String>>,
        _certificate_key: Option<Secret<String>>,
    ) -> CustomResult<Box<dyn RequestBuilder>, ApiClientError> {
        Err(ApiClientError::UnexpectedState.into())
    }

    async fn send_request(
        &self,
        _state: &dyn ApiClientWrapper,
        request: ConnectorRequest,
        _option_timeout_secs: Option<u64>,
        _forward_to_kafka: bool,
    ) -> CustomResult<reqwest::Response, ApiClientError> {
        let connector = request.headers.iter().find_map(|(name, value)| {
            (name.as_str() == X_CONNECTOR_NAME).then(|| match value {
                Maskable::Masked(secret) => secret.peek().clone(),
                Maskable::Normal(value) => value.clone(),
            })
        });
        if let Some(connector) = connector {
            self.connector_calls
                .lock()
                .expect("connector call log")
                .push(connector);
        }
        Err(ApiClientError::UnexpectedState.into())
    }

    fn add_request_id(&mut self, _request_id: RequestId) {}

    fn get_request_id(&self) -> Option<RequestId> {
        None
    }

    fn get_request_id_str(&self) -> Option<String> {
        None
    }

    fn add_flow_name(&mut self, _flow_name: String) {}
}

async fn mk_service(
    api_client: RecordingApiClient,
) -> impl Service<Request, Response = ServiceResponse<impl MessageBody>, Error = actix_web::Error> {
    // Both Ring and AWS-LC are enabled, so register a default provider as `tests/utils.rs` does.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let conf = Settings::new().expect("invalid settings");
    let request_body_limit = conf.server.request_body_limit;
    let tx: oneshot::Sender<()> = oneshot::channel().0;

    let app_state = Box::pin(AppState::with_storage(
        conf,
        StorageImpl::Mock,
        tx,
        Box::new(api_client),
        env!("CARGO_PKG_NAME"),
    ))
    .await;
    test::init_service(router::mk_app(app_state, request_body_limit)).await
}

async fn call<S, B>(app: &S, request: Request) -> (StatusCode, Value)
where
    S: Service<Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    let response = test::call_service(app, request).await;
    let status = response.status();
    let body = test::read_body(response).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn admin_header() -> (&'static str, String) {
    ("Authorization", format!("admin-api-key={ADMIN_API_KEY}"))
}

fn connector_account(connector: &str, profile_id: &Value, metadata: Value) -> Value {
    json!({
        "connector_type": "payment_processor",
        "connector_name": connector,
        "profile_id": profile_id,
        "connector_account_details": {
            "auth_type": "HeaderKey",
            "api_key": format!("{connector}_api_key")
        },
        "test_mode": true,
        "disabled": false,
        "payment_methods_enabled": [{
            "payment_method": "card",
            "payment_method_types": [{
                "payment_method_type": "credit",
                "card_networks": ["Visa", "Mastercard"],
                "minimum_amount": 0,
                "maximum_amount": 68607706,
                "recurring_enabled": false,
                "installment_payment_enabled": false
            }]
        }],
        "metadata": metadata
    })
}

/// Creates a merchant whose default order is PhonyPay then FauxPay, with PhonyPay's maintenance
/// window set to `phonypay_window`. Returns the merchant's API key.
async fn create_merchant<S, B>(app: &S, phonypay_window: (&str, &str)) -> String
where
    S: Service<Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    let merchant_id = format!("maintenance_{}", common_utils::generate_uuid_v4());

    let request = TestRequest::post()
        .uri("/accounts")
        .append_header(admin_header())
        .set_json(json!({ "merchant_id": merchant_id, "merchant_name": "Maintenance Test" }))
        .to_request();
    let (status, merchant) = call(app, request).await;
    assert_eq!(status, StatusCode::OK, "{merchant}");
    let profile_id = merchant["default_profile"].clone();

    let request = TestRequest::post()
        .uri(&format!("/api_keys/{merchant_id}"))
        .append_header(admin_header())
        .set_json(json!({ "name": "maintenance", "expiration": "2069-09-23T01:02:03.000Z" }))
        .to_request();
    let (status, created_key) = call(app, request).await;
    assert_eq!(status, StatusCode::OK, "{created_key}");
    let api_key = created_key["api_key"]
        .as_str()
        .expect("merchant api key")
        .to_owned();

    let (start, end) = phonypay_window;
    let accounts = [
        (
            PHONYPAY,
            json!({ "scheduled_maintenance": { "start": start, "end": end } }),
        ),
        (FAUXPAY, json!({})),
    ];
    // Created in this order, so the profile default order is PhonyPay then FauxPay.
    for (connector, metadata) in accounts {
        let request = TestRequest::post()
            .uri(&format!("/account/{merchant_id}/connectors"))
            .append_header(("api-key", api_key.as_str()))
            .set_json(connector_account(connector, &profile_id, metadata))
            .to_request();
        let (status, account) = call(app, request).await;
        assert_eq!(status, StatusCode::OK, "{account}");
    }

    api_key
}

/// Confirms a card payment that allows only PhonyPay.
async fn confirm_phonypay_only_payment<S, B>(app: &S, api_key: &str) -> (StatusCode, Value)
where
    S: Service<Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    let request = TestRequest::post()
        .uri("/payments")
        .append_header(("api-key", api_key))
        .set_json(json!({
            "amount": 6540,
            "currency": "USD",
            "confirm": true,
            "capture_method": "automatic",
            "authentication_type": "no_three_ds",
            "connector": [PHONYPAY],
            "payment_method": "card",
            "payment_method_type": "credit",
            "payment_method_data": {
                "card": {
                    "card_number": "4111111111111111",
                    "card_exp_month": "08",
                    "card_exp_year": "35",
                    "card_holder_name": "Joseph Doe",
                    "card_cvc": "999"
                }
            }
        }))
        .to_request();
    call(app, request).await
}

#[actix_web::test]
async fn phonypay_only_payment_in_maintenance_returns_ir_39_without_connector_calls() {
    let api_client = RecordingApiClient::default();
    let app = mk_service(api_client.clone()).await;

    // PhonyPay is in maintenance and is the only allowed connector.
    let api_key = create_merchant(&app, ACTIVE_WINDOW).await;
    let (status, body) = confirm_phonypay_only_payment(&app, &api_key).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "IR_39", "{body}");
    assert_eq!(api_client.calls_to(PHONYPAY), 0, "{body}");
    assert_eq!(api_client.calls_to(FAUXPAY), 0, "{body}");

    // Control: once PhonyPay's window is over, the same payment reaches PhonyPay (and the
    // recording client fails it). This shows the IR_39 above comes from maintenance and not
    // from an otherwise ineligible setup.
    let api_key = create_merchant(&app, PAST_WINDOW).await;
    let (_, body) = confirm_phonypay_only_payment(&app, &api_key).await;

    assert_ne!(body["error"]["code"], "IR_39", "{body}");
    assert!(api_client.calls_to(PHONYPAY) >= 1, "{body}");
    assert_eq!(api_client.calls_to(FAUXPAY), 0, "{body}");
}

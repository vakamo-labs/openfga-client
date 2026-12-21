#![allow(unused_imports)]

#[cfg(feature = "auth-middle")]
use tonic::service::interceptor::InterceptedService;
use tonic::{
    codegen::{Body, Bytes, StdError},
    service::interceptor::InterceptorLayer,
    transport::{Channel, Endpoint},
};

#[cfg(feature = "auth-middle")]
use crate::rejected_token::InvalidateRejectedToken;
use crate::{
    client::{OpenFgaClient, OpenFgaServiceClient},
    error::{Error, Result},
    generated::{
        ConsistencyPreference, CreateStoreRequest, ListStoresRequest, ReadRequest,
        ReadRequestTupleKey, Store, Tuple,
    },
};

#[cfg(feature = "auth-middle")]
/// Specialization of the [`OpenFgaServiceClient`] that includes optional
/// authentication with pre-shared keys (Bearer tokens), client credentials,
/// or any [`middle::Authorizer`].
/// For more fine-granular control, you can construct [`OpenFgaServiceClient`] directly
/// using interceptors for Authentication.
pub type BasicOpenFgaServiceClient = OpenFgaServiceClient<BasicAuthLayer>;

#[cfg(feature = "auth-middle")]
impl BasicOpenFgaServiceClient {
    /// Create a new client without authentication.
    ///
    /// # Errors
    /// * [`Error::InvalidEndpoint`] if the endpoint is not a valid URL.
    pub fn new_unauthenticated(endpoint: impl Into<url::Url>) -> Result<Self> {
        let endpoint = get_tonic_endpoint_logged(&endpoint.into())?;
        Ok(Self::new(InterceptedService::new(
            InvalidateRejectedToken::unauthenticated(endpoint.connect_lazy()),
            BasicAuthInterceptor::unauthenticated(),
        )))
    }

    /// Create a new client that sends a pre-shared key as a Bearer token.
    /// Pass the token without the `Bearer` prefix.
    ///
    /// # Errors
    /// * [`Error::InvalidEndpoint`] if the endpoint is not a valid URL.
    /// * [`Error::InvalidToken`] if the token is empty or holds a character other than visible ASCII without space.
    pub fn new_with_basic_auth(endpoint: impl Into<url::Url>, token: &str) -> Result<Self> {
        let authorizer = middle::Authorizer::bearer(token).map_err(|e| {
            tracing::error!("Could not construct OpenFGA client. Invalid token: {e}");
            Error::InvalidToken {
                reason: e.to_string(),
            }
        })?;
        Self::new_with_authorizer(endpoint, &authorizer)
    }

    /// Create a new client using client credentials. The client id and secret are sent to
    /// the token endpoint in an HTTP Basic header (`client_secret_basic`). The token is
    /// refreshed in the background before it expires, and replaced if OpenFGA rejects it, see
    /// [`InvalidateRejectedToken`].
    ///
    /// For another client authentication, such as `client_secret_post` or a JWT client assertion,
    /// build a [`middle::Authorizer`] and pass it to [`Self::new_with_authorizer`].
    ///
    /// An `http` token endpoint works only with `localhost` and loopback addresses. For another
    /// host, build the [`middle::Authorizer`] with `danger_allow_http(true)` and pass it to
    /// [`Self::new_with_authorizer`].
    ///
    /// The token endpoint is reached over TLS with the certificates of the operating system,
    /// which `SSL_CERT_FILE` and `SSL_CERT_DIR` can set.
    ///
    /// # Errors
    /// * [`Error::InvalidEndpoint`] if the endpoint is not a valid URL.
    /// * [`Error::CredentialRefreshError`] if the token endpoint URL or a scope is not valid,
    ///   or the first token could not be fetched.
    pub async fn new_with_client_credentials(
        endpoint: impl Into<url::Url>,
        client_id: &str,
        client_secret: &str,
        token_endpoint: impl Into<url::Url>,
        scopes: &[&str],
    ) -> Result<Self> {
        let endpoint = get_tonic_endpoint_logged(&endpoint.into())?;
        let authorizer = middle::Authorizer::client_credentials(
            token_endpoint.into(),
            middle::ClientAuthentication::client_secret_basic(client_id, client_secret),
        )
        .add_scopes(scopes)
        .build()
        .await
        .map_err(|e| {
            tracing::error!(
                "Could not construct OpenFGA client. Failed to fetch or refresh Client Credentials: {}",
                error_chain(&e)
            );
            Error::CredentialRefreshError(e)
        })?;
        Ok(Self::new_with_channel(endpoint.connect_lazy(), &authorizer))
    }

    /// Create a new client that authenticates every request with `authorizer`.
    ///
    /// Use it for any authentication of [`middle`]: for example the JWT bearer grant,
    /// a JWT client assertion, or tokens from a `middle::TokenSource` of your own.
    /// A token that OpenFGA rejects is replaced, see [`InvalidateRejectedToken`].
    ///
    /// # Errors
    /// * [`Error::InvalidEndpoint`] if the endpoint is not a valid URL.
    pub fn new_with_authorizer(
        endpoint: impl Into<url::Url>,
        authorizer: &middle::Authorizer,
    ) -> Result<Self> {
        let endpoint = get_tonic_endpoint_logged(&endpoint.into())?;
        Ok(Self::new_with_channel(endpoint.connect_lazy(), authorizer))
    }

    /// Create a new client that sends its requests on `channel` and authenticates them with
    /// `authorizer`.
    ///
    /// Use it for a channel of your own, for example with your own TLS roots or timeouts.
    /// A token that OpenFGA rejects is replaced, see [`InvalidateRejectedToken`].
    ///
    /// ```no_run
    /// use std::time::Duration;
    ///
    /// use openfga_client::{
    ///     client::BasicOpenFgaServiceClient, middle::Authorizer, tonic::transport::Endpoint,
    /// };
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let channel = Endpoint::from_static("http://localhost:8081")
    ///     .timeout(Duration::from_secs(5))
    ///     .connect_lazy();
    /// let authorizer = Authorizer::bearer("your-pre-shared-key")?;
    /// let client = BasicOpenFgaServiceClient::new_with_channel(channel, &authorizer);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn new_with_channel(channel: Channel, authorizer: &middle::Authorizer) -> Self {
        Self::new(InterceptedService::new(
            InvalidateRejectedToken::new(channel, authorizer),
            BasicAuthInterceptor::from(authorizer),
        ))
    }
}

impl<T> OpenFgaServiceClient<T>
where
    T: tonic::client::GrpcService<tonic::body::Body>,
    T::Error: Into<StdError>,
    T::ResponseBody: Body<Data = Bytes> + Send + 'static,
    <T::ResponseBody as Body>::Error: Into<StdError> + Send,
    T: Clone,
{
    /// Transform this service client into a higher-level [`OpenFgaClient`].
    pub fn into_client(self, store_id: &str, authorization_model_id: &str) -> OpenFgaClient<T> {
        OpenFgaClient::new(self, store_id, authorization_model_id)
    }

    /// Fetch a store by name.
    /// If no store is found, returns `Ok(None)`.
    ///
    /// # Errors
    /// * [`Error::AmbiguousStoreName`] if multiple stores with the same name are found.
    /// * [`Error::RequestFailed`] if the request to OpenFGA fails.
    pub async fn get_store_by_name(&mut self, store_name: &str) -> Result<Option<Store>> {
        let stores = self
            .list_stores(ListStoresRequest {
                page_size: Some(2),
                continuation_token: String::new(),
                name: store_name.to_string(),
            })
            .await
            .map_err(|e| {
                tracing::error!("Failed to list stores in OpenFGA: {e}");
                Error::RequestFailed(Box::new(e))
            })?
            .into_inner();
        let num_stores = stores.stores.len();

        match stores.stores.first() {
            Some(store) => {
                if num_stores > 1 {
                    tracing::error!("Multiple stores with the name `{}` found", store_name);
                    Err(Error::AmbiguousStoreName(store_name.to_string()))
                } else {
                    Ok(Some(store.clone()))
                }
            }
            None => Ok(None),
        }
    }

    /// Get a store by name or create it if it doesn't exist.
    /// Returns information about the store, including its ID.
    ///
    /// # Errors
    /// * [`Error::RequestFailed`] If a request to OpenFGA fails.
    /// * [`Error::AmbiguousStoreName`] If multiple stores with the same name are found.
    pub async fn get_or_create_store(&mut self, store_name: &str) -> Result<Store> {
        let store = self.get_store_by_name(store_name).await?;
        match store {
            None => {
                tracing::debug!("OpenFGA Store {} not found. Creating it.", store_name);
                let store = self
                    .create_store(CreateStoreRequest {
                        name: store_name.to_owned(),
                    })
                    .await
                    .map_err(|e| {
                        tracing::error!("Failed to create store in OpenFGA: {e}");
                        Error::RequestFailed(Box::new(e))
                    })?
                    .into_inner();
                Ok(Store {
                    id: store.id,
                    name: store.name,
                    created_at: store.created_at,
                    updated_at: store.updated_at,
                    deleted_at: None,
                })
            }
            Some(store) => Ok(store),
        }
    }

    /// Wrapper around [`Self::read`] that reads all pages of the result, handling pagination.
    ///
    /// `tuple` may be:
    ///
    /// * `Some(filter)` — returns tuples matching the filter. The OpenFGA
    ///   server requires `filter.object` to specify at least an object type,
    ///   AND requires either a non-empty `filter.user` or a non-empty object
    ///   id; a bare `"type:"` prefix on its own is rejected.
    /// * `None` — **enumerates every tuple in the store**, paginating to
    ///   completion. This is the supported global-tuple-enumeration primitive
    ///   and is what the OpenFGA CLI's `fga store export` uses internally.
    ///
    /// `page_size` is capped at 100 by the OpenFGA Read RPC (proto-level
    /// validation, not configurable).
    ///
    /// # Errors
    /// * [`Error::RequestFailed`] If a request to OpenFGA fails.
    /// * [`Error::TooManyPages`] If the number of pages read exceeds `max_pages`.
    pub async fn read_all_pages(
        &mut self,
        store_id: &str,
        tuple: Option<impl Into<ReadRequestTupleKey>>,
        consistency: impl Into<ConsistencyPreference>,
        page_size: i32,
        max_pages: u32,
    ) -> Result<Vec<Tuple>> {
        let mut continuation_token = String::new();
        let tuple = tuple.map(Into::into);
        let mut tuples = Vec::new();
        let mut count = 0;
        let consistency = consistency.into();

        loop {
            let read_request = ReadRequest {
                store_id: store_id.to_owned(),
                tuple_key: tuple.clone(),
                page_size: Some(page_size),
                continuation_token: continuation_token.clone(),
                consistency: consistency.into(),
            };
            let response = self
                .read(read_request.clone())
                .await
                .map_err(|e| {
                    tracing::error!(
                        "Failed to read from OpenFGA: {e}. Request: {:?}",
                        read_request
                    );
                    Error::RequestFailed(Box::new(e))
                })?
                .into_inner();
            tuples.extend(response.tuples);
            continuation_token.clone_from(&response.continuation_token);
            count += 1;
            if count > max_pages {
                return Err(Error::TooManyPages { max_pages, tuple });
            }
            if continuation_token.is_empty() {
                break;
            }
        }

        Ok(tuples)
    }
}

/// The service of a [`BasicOpenFgaServiceClient`]: a channel with an [`InvalidateRejectedToken`]
/// and a [`BasicAuthInterceptor`].
#[cfg(feature = "auth-middle")]
pub type BasicAuthLayer =
    InterceptedService<InvalidateRejectedToken<Channel>, BasicAuthInterceptor>;

/// Puts the `Authorization` header of a [`middle::Authorizer`] on every request that has none,
/// or, made with [`BasicAuthInterceptor::unauthenticated`], sends every request unchanged.
///
/// For a [`BasicOpenFgaServiceClient`] with a channel of your own, for example with your own TLS
/// roots or timeouts, use [`BasicOpenFgaServiceClient::new_with_channel`].
#[cfg(feature = "auth-middle")]
#[derive(Clone, Debug)]
pub struct BasicAuthInterceptor(Option<middle::Interceptor>);

#[cfg(feature = "auth-middle")]
impl BasicAuthInterceptor {
    /// An interceptor that sends every request unchanged.
    #[must_use]
    pub fn unauthenticated() -> Self {
        Self(None)
    }
}

#[cfg(feature = "auth-middle")]
impl From<&middle::Authorizer> for BasicAuthInterceptor {
    fn from(authorizer: &middle::Authorizer) -> Self {
        Self(Some(authorizer.interceptor()))
    }
}

/// `error` and its sources, joined by `: `.
#[cfg(feature = "auth-middle")]
fn error_chain(error: &dyn std::error::Error) -> String {
    std::iter::successors(Some(error), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

#[cfg(feature = "auth-middle")]
impl tonic::service::Interceptor for BasicAuthInterceptor {
    fn call(
        &mut self,
        request: tonic::Request<()>,
    ) -> std::result::Result<tonic::Request<()>, tonic::Status> {
        match &mut self.0 {
            Some(interceptor) => interceptor.call(request),
            None => Ok(request),
        }
    }
}

#[cfg(feature = "auth-middle")]
fn get_tonic_endpoint_logged(endpoint: &url::Url) -> Result<Endpoint> {
    let ep = Endpoint::new(endpoint.to_string()).map_err(|e| {
        tracing::error!("Could not construct OpenFGA client. Invalid endpoint `{endpoint}`: {e}");
        Error::InvalidEndpoint(endpoint.to_string())
    })?;

    // Configure TLS if the endpoint uses HTTPS
    if endpoint.scheme() == "https" {
        #[cfg(feature = "tls-rustls")]
        {
            use tonic::transport::ClientTlsConfig;
            let tls_config = ClientTlsConfig::new().with_enabled_roots();
            return ep.tls_config(tls_config).map_err(|e| {
                tracing::error!(
                    "Could not configure TLS for OpenFGA client endpoint `{endpoint}`: {e}"
                );
                Error::TlsConfigurationFailed {
                    endpoint: endpoint.to_string(),
                    reason: e.to_string(),
                }
            });
        }
        #[cfg(not(feature = "tls-rustls"))]
        {
            return Err(Error::TlsConfigurationFailed {
                endpoint: endpoint.to_string(),
                reason: "HTTPS endpoint requires the `tls-rustls` feature to be enabled"
                    .to_string(),
            });
        }
    }

    Ok(ep)
}

#[cfg(test)]
pub(crate) mod test {
    use needs_env_var::needs_env_var;

    #[cfg(feature = "auth-middle")]
    mod auth {
        use tonic::service::Interceptor as _;

        use super::super::*;

        fn authorization_header(
            interceptor: &mut BasicAuthInterceptor,
            request: tonic::Request<()>,
        ) -> Option<String> {
            interceptor
                .call(request)
                .unwrap()
                .metadata()
                .get("authorization")
                .map(|value| value.to_str().unwrap().to_string())
        }

        #[test]
        fn an_unauthenticated_interceptor_sends_no_authorization_header() {
            let mut interceptor = BasicAuthInterceptor::unauthenticated();
            assert_eq!(
                authorization_header(&mut interceptor, tonic::Request::new(())),
                None
            );
        }

        #[test]
        fn a_bearer_authorizer_sets_the_authorization_header() {
            let authorizer = middle::Authorizer::bearer("test-token").unwrap();
            let mut interceptor = BasicAuthInterceptor::from(&authorizer);
            assert_eq!(
                authorization_header(&mut interceptor, tonic::Request::new(())),
                Some("Bearer test-token".to_string())
            );
        }

        #[test]
        fn the_authorization_header_of_a_request_is_kept() {
            let authorizer = middle::Authorizer::bearer("test-token").unwrap();
            let mut interceptor = BasicAuthInterceptor::from(&authorizer);
            let mut request = tonic::Request::new(());
            request
                .metadata_mut()
                .insert("authorization", "Bearer own-token".parse().unwrap());
            assert_eq!(
                authorization_header(&mut interceptor, request),
                Some("Bearer own-token".to_string())
            );
        }

        #[tokio::test]
        async fn client_credentials_refuse_an_http_token_endpoint_on_another_host() {
            let err = BasicOpenFgaServiceClient::new_with_client_credentials(
                url::Url::parse("http://localhost:8081").unwrap(),
                "test-client",
                "test-secret",
                url::Url::parse("http://idp.example.com/token").unwrap(),
                &[],
            )
            .await
            .unwrap_err();
            assert!(
                matches!(
                    &err,
                    Error::CredentialRefreshError(middle::Error::Config(
                        middle::ConfigError::HttpTokenUrl(host)
                    )) if host == "idp.example.com"
                ),
                "{err}"
            );
        }
    }

    // #[needs_env_var(TEST_OPENFGA_CLIENT_GRPC_URL)]
    #[cfg(feature = "auth-middle")]
    mod openfga {
        use std::collections::{HashMap, HashSet};

        use super::super::*;
        use crate::{
            client::{
                TupleKey, WriteAuthorizationModelRequest, WriteAuthorizationModelResponse,
                WriteRequest, WriteRequestWrites,
            },
            generated::AuthorizationModel,
        };

        fn get_basic_client() -> BasicOpenFgaServiceClient {
            let endpoint = std::env::var("TEST_OPENFGA_CLIENT_GRPC_URL").unwrap();
            BasicOpenFgaServiceClient::new_unauthenticated(url::Url::parse(&endpoint).unwrap())
                .expect("Client can be created")
        }

        async fn new_store() -> (BasicOpenFgaServiceClient, Store) {
            let mut client = get_basic_client();
            let store_name = format!("store-{}", uuid::Uuid::now_v7());
            let store = client
                .get_or_create_store(&store_name)
                .await
                .expect("Store can be created");
            (client, store)
        }

        async fn create_entitlements_model(
            client: &mut BasicOpenFgaServiceClient,
            store: &Store,
        ) -> WriteAuthorizationModelResponse {
            let schema = include_str!("../tests/sample-store/entitlements/schema.json");
            let model: AuthorizationModel =
                serde_json::from_str(schema).expect("Schema can be deserialized");
            let auth_model = client
                .write_authorization_model(WriteAuthorizationModelRequest {
                    store_id: store.id.clone(),
                    type_definitions: model.type_definitions,
                    schema_version: model.schema_version,
                    conditions: model.conditions,
                })
                .await
                .expect("Auth model can be written");

            auth_model.into_inner()
        }

        #[tokio::test]
        async fn test_get_store_by_name_many() {
            let mut client = get_basic_client();

            let mut stores = HashMap::new();
            for _i in 0..201 {
                let store_name = format!("store-{}", uuid::Uuid::now_v7());
                let r = client
                    .get_or_create_store(&store_name)
                    .await
                    .expect("Store can be created");
                assert_eq!(store_name, r.name);
                stores.insert(store_name, r.id);
            }

            for (store_name, store_id) in stores {
                let store = client
                    .get_store_by_name(&store_name)
                    .await
                    .expect("Store can be fetched")
                    .expect("Store exists");
                assert_eq!(store_id, store.id);
            }
        }

        #[tokio::test]
        async fn test_get_store_by_name_non_existant() {
            let mut client = get_basic_client();
            let store = client
                .get_store_by_name("non-existent-store")
                .await
                .unwrap();
            assert!(store.is_none());
        }

        #[tokio::test]
        async fn test_get_or_create_store() {
            let mut client = get_basic_client();
            let store_name = format!("store-{}", uuid::Uuid::now_v7());
            let store = client.get_or_create_store(&store_name).await.unwrap();
            let store2 = client.get_or_create_store(&store_name).await.unwrap();
            assert_eq!(store.id, store2.id);
        }

        #[tokio::test]
        async fn test_read_all_pages_many() {
            let (mut client, store) = new_store().await;
            let auth_model = create_entitlements_model(&mut client, &store).await;
            let object = "organization:org-1";

            let users = (0..501)
                .map(|i| format!("user:u-{i}"))
                .collect::<Vec<String>>();

            for user in &users {
                client
                    .write(WriteRequest {
                        authorization_model_id: auth_model.authorization_model_id.clone(),
                        store_id: store.id.clone(),
                        writes: Some(WriteRequestWrites {
                            on_duplicate: String::new(),
                            tuple_keys: vec![TupleKey {
                                user: user.clone(),
                                relation: "member".to_string(),
                                object: object.to_string(),
                                condition: None,
                            }],
                        }),
                        deletes: None,
                    })
                    .await
                    .expect("Write can be done");
            }

            let tuples = client
                .read_all_pages(
                    &store.id,
                    Some(ReadRequestTupleKey {
                        user: String::new(),
                        relation: "member".to_string(),
                        object: object.to_string(),
                    }),
                    ConsistencyPreference::HigherConsistency,
                    100,
                    6,
                )
                .await
                .expect("Read can be done");

            assert_eq!(tuples.len(), 501);
            assert_eq!(
                tuples
                    .iter()
                    .map(|t| t.key.clone().unwrap().user)
                    .collect::<HashSet<String>>(),
                HashSet::from_iter(users)
            );
        }

        #[tokio::test]
        async fn test_real_all_pages_empty() {
            let (mut client, store) = new_store().await;
            let tuples = client
                .read_all_pages(
                    &store.id,
                    Some(ReadRequestTupleKey {
                        user: String::new(),
                        relation: "member".to_string(),
                        object: "organization:org-1".to_string(),
                    }),
                    ConsistencyPreference::HigherConsistency,
                    100,
                    5,
                )
                .await
                .expect("Read can be done");

            assert!(tuples.is_empty());
        }

        /// Direct low-level verification that `read_all_pages` with no filter
        /// (`tuple=None`) returns *every* tuple in the store, across multiple
        /// pages. Mirrors the high-level test in
        /// `model_client::tests::openfga::test_read_all_pages_empty_tuple` but
        /// exercises the [`OpenFgaServiceClient::read_all_pages`] entry point
        /// directly so it doesn't regress if the high-level wrapper changes.
        #[tokio::test]
        async fn test_read_all_pages_unfiltered() {
            let (mut client, store) = new_store().await;
            let auth_model = create_entitlements_model(&mut client, &store).await;

            // 250 distinct (user, relation, object) tuples spread across multiple
            // objects so no single-key filter could fetch them. With page_size=100,
            // this forces 3 pages of pagination.
            let total = 250;
            for i in 0..total {
                client
                    .write(WriteRequest {
                        authorization_model_id: auth_model.authorization_model_id.clone(),
                        store_id: store.id.clone(),
                        writes: Some(WriteRequestWrites {
                            on_duplicate: String::new(),
                            tuple_keys: vec![TupleKey {
                                user: format!("user:u-{i}"),
                                relation: "member".to_string(),
                                object: format!("organization:org-{}", i % 5),
                                condition: None,
                            }],
                        }),
                        deletes: None,
                    })
                    .await
                    .expect("write can be done");
            }

            let tuples = client
                .read_all_pages(
                    &store.id,
                    None::<ReadRequestTupleKey>,
                    ConsistencyPreference::HigherConsistency,
                    100,
                    10,
                )
                .await
                .expect("unfiltered read_all_pages must succeed");

            assert_eq!(
                tuples.len(),
                total,
                "unfiltered read_all_pages must return every tuple in the store"
            );
        }

        /// Regression test for the off-by-two pagination cap.
        ///
        /// `max_pages = N` is contractually documented as "the read errors if
        /// the response would require more than N pages". The pre-fix logic
        /// allowed up to `N + 2` pages of data to come back successfully (the
        /// counter was checked before being incremented, so `count > max_pages`
        /// only fired two iterations after the limit was reached).
        ///
        /// We write enough data to require 3 pages and ask for `max_pages = 1`
        /// — the call must error with [`Error::TooManyPages`], not return
        /// silently.
        #[tokio::test]
        async fn test_read_all_pages_max_pages_enforced() {
            let (mut client, store) = new_store().await;
            let auth_model = create_entitlements_model(&mut client, &store).await;

            // 3 pages worth at page_size=100 → 250 tuples.
            for i in 0..250 {
                client
                    .write(WriteRequest {
                        authorization_model_id: auth_model.authorization_model_id.clone(),
                        store_id: store.id.clone(),
                        writes: Some(WriteRequestWrites {
                            on_duplicate: String::new(),
                            tuple_keys: vec![TupleKey {
                                user: format!("user:u-{i}"),
                                relation: "member".to_string(),
                                object: "organization:org-1".to_string(),
                                condition: None,
                            }],
                        }),
                        deletes: None,
                    })
                    .await
                    .expect("write can be done");
            }

            let result = client
                .read_all_pages(
                    &store.id,
                    None::<ReadRequestTupleKey>,
                    ConsistencyPreference::HigherConsistency,
                    100,
                    1, // strictly fewer than the 3 pages of data
                )
                .await;

            match result {
                Err(Error::TooManyPages { max_pages, .. }) => {
                    assert_eq!(max_pages, 1);
                }
                Err(other) => panic!("expected TooManyPages, got {other:?}"),
                Ok(tuples) => panic!(
                    "expected TooManyPages error, got Ok with {} tuples",
                    tuples.len()
                ),
            }
        }
    }
}

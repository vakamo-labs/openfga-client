//! Tells the [`middle::Authorizer`] of a client which token OpenFGA rejected.

use std::{
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

use http::{HeaderValue, StatusCode, header::AUTHORIZATION};
use http_body::{Frame, SizeHint};
use tonic::{
    body::Body,
    codegen::{BoxFuture, Bytes, Service},
};

use crate::generated::AuthErrorCode;

const GRPC_STATUS: &str = "grpc-status";

/// The minimum time between two invalidations. If the replacement is rejected too, another token
/// does not help, and dropping it would fail the requests that other servers still accept.
const MIN_INVALIDATION_INTERVAL: Duration = Duration::from_secs(60);

/// Calls [`middle::Authorizer::invalidate`] when OpenFGA rejects the current token of the
/// authorizer, so that later requests are sent with a new one.
///
/// The rejected request is not retried, and its error is passed on unchanged. Until the new token
/// arrives, requests fail with the status `unavailable`. A pre-shared key cannot be replaced, so
/// nothing changes for an authorizer made with [`middle::Authorizer::bearer`].
///
/// A client and its clones invalidate at most one token per minute. Until then, a token that is
/// rejected stays in use. So if one of several servers rejects a token that the others accept, most
/// requests still succeed, and if no token is accepted, callers see the error of OpenFGA.
///
/// With [`middle::AuthorizerBuilder::disable_refresh`], a rejected token is dropped and not
/// replaced.
///
/// The constructors of [`BasicOpenFgaServiceClient`](crate::client::BasicOpenFgaServiceClient) use
/// this service. For a channel of your own, use
/// [`new_with_channel`](crate::client::BasicOpenFgaServiceClient::new_with_channel).
#[derive(Clone, Debug)]
pub struct InvalidateRejectedToken<S> {
    inner: S,
    authorizer: Option<middle::Authorizer>,
    /// When a token was last invalidated, shared by all clones.
    last_invalidation: Arc<Mutex<Option<Instant>>>,
}

impl<S> InvalidateRejectedToken<S> {
    /// Watch the responses of `inner` for rejected tokens of `authorizer`.
    pub(crate) fn new(inner: S, authorizer: &middle::Authorizer) -> Self {
        Self {
            inner,
            authorizer: Some(authorizer.clone()),
            last_invalidation: Arc::default(),
        }
    }

    /// Pass every request and response of `inner` on unchanged.
    pub(crate) fn unauthenticated(inner: S) -> Self {
        Self {
            inner,
            authorizer: None,
            last_invalidation: Arc::default(),
        }
    }
}

impl<S> Service<http::Request<Body>> for InvalidateRejectedToken<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>>,
    S::Future: Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = S::Error;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let sent = self.authorizer.as_ref().and_then(|authorizer| {
            Some(SentHeader {
                header: request.headers().get(AUTHORIZATION)?.clone(),
                authorizer: authorizer.clone(),
                last_invalidation: Arc::clone(&self.last_invalidation),
            })
        });
        let response = self.inner.call(request);
        Box::pin(async move {
            let response = response.await?;
            Ok(match sent {
                Some(sent) => sent.check(response),
                None => response,
            })
        })
    }
}

/// The `Authorization` header of one request.
struct SentHeader {
    header: HeaderValue,
    authorizer: middle::Authorizer,
    last_invalidation: Arc<Mutex<Option<Instant>>>,
}

impl SentHeader {
    /// Look for a rejection in the headers of `response`, or else in its trailers once they arrive.
    fn check(self, response: http::Response<Body>) -> http::Response<Body> {
        if let Some(grpc_status) = response.headers().get(GRPC_STATUS) {
            if is_rejection(grpc_status) {
                self.invalidate();
            }
            return response;
        }
        // A proxy may answer without a gRPC status. tonic maps 401 to `unauthenticated`.
        if response.status() == StatusCode::UNAUTHORIZED {
            self.invalidate();
            return response;
        }
        response.map(|body| {
            Body::new(CheckTrailers {
                body,
                sent: Some(self),
            })
        })
    }

    /// Invalidate the current token if it is the one that was sent. If it is not, the token was
    /// replaced in the meantime, or the caller set a header of its own.
    fn invalidate(self) {
        let mut last = self
            .last_invalidation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if last.is_some_and(|last| last.elapsed() < MIN_INVALIDATION_INTERVAL) {
            tracing::debug!("OpenFGA rejected a token soon after another one. Keeping it.");
            return;
        }
        if let Ok(current) = self.authorizer.token_header()
            && *current.header() == self.header
            && self.authorizer.invalidate(&current)
        {
            *last = Some(Instant::now());
            tracing::debug!("OpenFGA rejected the current token. Requesting a new one.");
        }
    }
}

/// Whether a `grpc-status` says that the server does not accept the token.
///
/// OpenFGA answers with codes of its own, which tonic shows as `unknown`. `BearerTokenMissing` and
/// `Forbidden` are left out, because another token does not help.
fn is_rejection(grpc_status: &HeaderValue) -> bool {
    let Some(code) = grpc_status
        .to_str()
        .ok()
        .and_then(|code| code.parse::<i32>().ok())
    else {
        return false;
    };
    code == i32::from(tonic::Code::Unauthenticated)
        || matches!(
            AuthErrorCode::try_from(code),
            Ok(AuthErrorCode::AuthFailedInvalidSubject
                | AuthErrorCode::AuthFailedInvalidAudience
                | AuthErrorCode::AuthFailedInvalidIssuer
                | AuthErrorCode::InvalidClaims
                | AuthErrorCode::AuthFailedInvalidBearerToken
                | AuthErrorCode::Unauthenticated)
        )
}

/// Passes every frame of a body on as it arrives, and looks for a rejection in the trailers.
struct CheckTrailers {
    body: Body,
    sent: Option<SentHeader>,
}

impl http_body::Body for CheckTrailers {
    type Data = Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let frame = ready!(http_body::Body::poll_frame(Pin::new(&mut self.body), cx));
        if let Some(Ok(frame)) = &frame
            && let Some(grpc_status) = frame.trailers_ref().and_then(|t| t.get(GRPC_STATUS))
            && is_rejection(grpc_status)
            && let Some(sent) = self.sent.take()
        {
            sent.invalidate();
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        http_body::Body::is_end_stream(&self.body)
    }

    fn size_hint(&self) -> SizeHint {
        http_body::Body::size_hint(&self.body)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        convert::Infallible,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use http::HeaderMap;
    use tokio::sync::Notify;
    use tonic::{
        Code,
        transport::{Server, server::TcpIncoming},
    };

    use super::*;
    use crate::client::{BasicOpenFgaServiceClient, ListStoresRequest};

    const _: () = {
        const fn assert_clone_send_sync<T: Clone + Send + Sync + 'static>() {}
        assert_clone_send_sync::<BasicOpenFgaServiceClient>();
    };

    /// Returns `token-1`, `token-2` and so on, and counts them.
    #[derive(Debug, Default)]
    struct NumberedTokens(AtomicUsize);

    impl middle::TokenSource for NumberedTokens {
        async fn token(
            &self,
            _context: &middle::TokenContext,
        ) -> Result<middle::AccessToken, middle::SourceError> {
            let number = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let token = middle::AccessToken::new(format!("token-{number}"))?;
            Ok(token.with_expires_in(Duration::from_secs(3600)))
        }
    }

    async fn numbered_tokens() -> (middle::Authorizer, Arc<NumberedTokens>) {
        let source = Arc::new(NumberedTokens::default());
        let authorizer = middle::Authorizer::from_source(Arc::clone(&source))
            .build()
            .await
            .unwrap();
        (authorizer, source)
    }

    fn current_header(authorizer: &middle::Authorizer) -> String {
        let header = authorizer.authorization_header().unwrap();
        header.to_str().unwrap().to_string()
    }

    #[derive(Clone, Copy, Debug)]
    enum Rejection {
        /// A `grpc-status` in the headers of a response without a body.
        Headers(&'static str),
        /// A `grpc-status` in the trailers, as OpenFGA sends it.
        Trailers(&'static str),
        /// HTTP 401 without a `grpc-status`.
        Http401,
    }

    /// Lets a test act while the server holds a request.
    #[derive(Default)]
    struct Hold {
        arrived: Notify,
        release: Notify,
    }

    /// A gRPC server that accepts only `accepted` and answers every other request with `rejection`.
    #[derive(Clone)]
    struct MockServer {
        accepted: &'static str,
        rejection: Rejection,
        hold: Option<Arc<Hold>>,
        /// The `Authorization` header of every request.
        seen: Arc<Mutex<Vec<Option<String>>>>,
    }

    impl MockServer {
        fn new(rejection: Rejection) -> Self {
            Self {
                accepted: "Bearer token-2",
                rejection,
                hold: None,
                seen: Arc::default(),
            }
        }

        /// Serve on a free port until the runtime of the test ends.
        fn start(&self) -> url::Url {
            let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let address = incoming.local_addr().unwrap();
            tokio::spawn(Server::builder().serve_with_incoming(self.clone(), incoming));
            format!("http://{address}").parse().unwrap()
        }

        fn seen(&self) -> Vec<Option<String>> {
            self.seen.lock().unwrap().clone()
        }

        fn answer(&self, authorization: Option<&str>) -> http::Response<Body> {
            let response = http::Response::builder().header("content-type", "application/grpc");
            if authorization == Some(self.accepted) {
                // An uncompressed message of length 0: the default `ListStoresResponse`.
                let message = Frame::data(Bytes::from_static(&[0; 5]));
                return response
                    .body(Body::new(Frames([message, trailers("0")].into())))
                    .unwrap();
            }
            match self.rejection {
                Rejection::Headers(code) => response.header(GRPC_STATUS, code).body(Body::empty()),
                Rejection::Trailers(code) => {
                    response.body(Body::new(Frames([trailers(code)].into())))
                }
                Rejection::Http401 => http::Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body(Body::empty()),
            }
            .unwrap()
        }
    }

    impl Service<http::Request<Body>> for MockServer {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Self::Error>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<Body>) -> Self::Future {
            let server = self.clone();
            Box::pin(async move {
                let authorization = request
                    .headers()
                    .get(AUTHORIZATION)
                    .map(|header| header.to_str().unwrap().to_string());
                server.seen.lock().unwrap().push(authorization.clone());
                if let Some(hold) = &server.hold {
                    hold.arrived.notify_one();
                    hold.release.notified().await;
                }
                Ok(server.answer(authorization.as_deref()))
            })
        }
    }

    struct Frames(VecDeque<Frame<Bytes>>);

    impl http_body::Body for Frames {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(self.0.pop_front().map(Ok))
        }
    }

    fn trailers(grpc_status: &'static str) -> Frame<Bytes> {
        let mut trailers = HeaderMap::new();
        trailers.insert(GRPC_STATUS, HeaderValue::from_static(grpc_status));
        Frame::trailers(trailers)
    }

    /// Send one request and return the code of its error.
    async fn error_code(client: &mut BasicOpenFgaServiceClient) -> Code {
        client
            .list_stores(ListStoresRequest::default())
            .await
            .unwrap_err()
            .code()
    }

    async fn assert_token_is_replaced(rejection: Rejection, expected: Code) {
        let server = MockServer::new(rejection);
        let (authorizer, _) = numbered_tokens().await;
        let mut client =
            BasicOpenFgaServiceClient::new_with_authorizer(server.start(), &authorizer).unwrap();

        // The caller sees the error, and the request is not sent again.
        assert_eq!(error_code(&mut client).await, expected, "{rejection:?}");
        assert_eq!(server.seen(), [Some("Bearer token-1".to_string())]);

        // middle requests the new token 1 s after the first one.
        authorizer.wait_for_header().await.unwrap();
        client
            .list_stores(ListStoresRequest::default())
            .await
            .unwrap();
        assert_eq!(
            server.seen(),
            [
                Some("Bearer token-1".to_string()),
                Some("Bearer token-2".to_string())
            ],
            "{rejection:?}"
        );
    }

    #[tokio::test]
    async fn the_request_after_a_rejection_in_the_headers_has_a_new_token() {
        assert_token_is_replaced(Rejection::Headers("16"), Code::Unauthenticated).await;
    }

    #[tokio::test]
    async fn the_request_after_a_rejection_in_the_trailers_has_a_new_token() {
        assert_token_is_replaced(Rejection::Trailers("16"), Code::Unauthenticated).await;
    }

    #[tokio::test]
    async fn the_request_after_an_openfga_invalid_claims_error_has_a_new_token() {
        // tonic does not know the codes of OpenFGA.
        assert_token_is_replaced(Rejection::Trailers("1004"), Code::Unknown).await;
    }

    #[tokio::test]
    async fn the_request_after_an_openfga_unauthenticated_error_has_a_new_token() {
        assert_token_is_replaced(Rejection::Trailers("1500"), Code::Unknown).await;
    }

    #[tokio::test]
    async fn the_request_after_http_401_has_a_new_token() {
        assert_token_is_replaced(Rejection::Http401, Code::Unauthenticated).await;
    }

    #[tokio::test]
    async fn a_second_rejection_within_the_interval_keeps_the_token() {
        let mut server = MockServer::new(Rejection::Trailers("1004"));
        server.accepted = "none";
        let (authorizer, source) = numbered_tokens().await;
        let mut client =
            BasicOpenFgaServiceClient::new_with_authorizer(server.start(), &authorizer).unwrap();

        error_code(&mut client).await;
        authorizer.wait_for_header().await.unwrap();
        assert_eq!(current_header(&authorizer), "Bearer token-2");

        // `token-2` is rejected too, and stays in use. A clone shares the interval.
        for client in [&mut client.clone(), &mut client] {
            assert_eq!(error_code(client).await, Code::Unknown);
        }
        assert_eq!(current_header(&authorizer), "Bearer token-2");
        assert_eq!(source.0.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_rejection_after_the_interval_invalidates_again() {
        let (authorizer, _) = numbered_tokens().await;
        let reject = |last: Instant| {
            SentHeader {
                header: authorizer.authorization_header().unwrap(),
                authorizer: authorizer.clone(),
                last_invalidation: Arc::new(Mutex::new(Some(last))),
            }
            .invalidate();
        };
        let now = Instant::now();

        reject(now);
        assert!(authorizer.token_header().is_ok());
        reject(now.checked_sub(MIN_INVALIDATION_INTERVAL).unwrap());
        assert!(authorizer.token_header().is_err());
    }

    #[tokio::test]
    async fn a_late_rejection_of_a_replaced_token_keeps_the_new_token() {
        let hold = Arc::new(Hold::default());
        let mut server = MockServer::new(Rejection::Trailers("1004"));
        server.hold = Some(Arc::clone(&hold));
        let (authorizer, source) = numbered_tokens().await;
        let mut client =
            BasicOpenFgaServiceClient::new_with_authorizer(server.start(), &authorizer).unwrap();

        let late = tokio::spawn(async move { error_code(&mut client).await });
        hold.arrived.notified().await;
        authorizer.invalidate(&authorizer.token_header().unwrap());
        authorizer.wait_for_header().await.unwrap();
        assert_eq!(current_header(&authorizer), "Bearer token-2");

        hold.release.notify_one();
        assert_eq!(late.await.unwrap(), Code::Unknown);
        assert_eq!(server.seen(), [Some("Bearer token-1".to_string())]);
        assert_eq!(current_header(&authorizer), "Bearer token-2");
        assert_eq!(source.0.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_rejected_header_of_the_caller_keeps_the_token() {
        let server = MockServer::new(Rejection::Trailers("1004"));
        let (authorizer, _) = numbered_tokens().await;
        let mut client =
            BasicOpenFgaServiceClient::new_with_authorizer(server.start(), &authorizer).unwrap();

        let mut request = tonic::Request::new(ListStoresRequest::default());
        request
            .metadata_mut()
            .insert("authorization", "Bearer own-token".parse().unwrap());
        client.list_stores(request).await.unwrap_err();

        assert_eq!(server.seen(), [Some("Bearer own-token".to_string())]);
        assert_eq!(current_header(&authorizer), "Bearer token-1");
    }

    #[tokio::test]
    async fn other_errors_keep_the_token() {
        // `PERMISSION_DENIED`, `UNAVAILABLE`, and the `bearer_token_missing` and `forbidden` of
        // OpenFGA.
        for code in ["7", "14", "1010", "1600"] {
            for rejection in [Rejection::Headers(code), Rejection::Trailers(code)] {
                let server = MockServer::new(rejection);
                let (authorizer, _) = numbered_tokens().await;
                let mut client =
                    BasicOpenFgaServiceClient::new_with_authorizer(server.start(), &authorizer)
                        .unwrap();

                error_code(&mut client).await;

                assert_eq!(server.seen().len(), 1, "{rejection:?}");
                assert_eq!(
                    current_header(&authorizer),
                    "Bearer token-1",
                    "{rejection:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn clients_without_a_replaceable_token_see_every_rejection() {
        for rejection in [Rejection::Headers("16"), Rejection::Trailers("16")] {
            let server = MockServer::new(rejection);
            let url = server.start();
            let mut unauthenticated =
                BasicOpenFgaServiceClient::new_unauthenticated(url.clone()).unwrap();
            let mut api_key = BasicOpenFgaServiceClient::new_with_basic_auth(url, "key").unwrap();

            for client in [&mut unauthenticated, &mut api_key] {
                for _ in 0..2 {
                    assert_eq!(
                        error_code(client).await,
                        Code::Unauthenticated,
                        "{rejection:?}"
                    );
                }
            }

            let key = Some("Bearer key".to_string());
            assert_eq!(server.seen(), [None, None, key.clone(), key]);
        }
    }
}

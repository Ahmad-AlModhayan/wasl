//! The version range in the handshake, on a real socket, with hand-built peers from before ranges.

use crate::auth::{self, ClientProof, DaemonProof, Token};
use crate::proto::{Behind, VersionRange};
use crate::{Client, ClientError, Handler, Paths, RemoteError, Server, transport};
use serde_json::{Value, json};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Nothing;

#[async_trait::async_trait]
impl Handler for Nothing {
    async fn handle(&self, _: crate::Request) -> Result<Value, RemoteError> {
        Ok(Value::Null)
    }
}

fn r(min: u32, max: u32) -> VersionRange {
    VersionRange { min, max }
}

fn daemon(dir: &std::path::Path, range: VersionRange) -> Paths {
    let paths = Paths::at(dir);
    let server = Server::bind(&paths, Arc::new(Nothing), "test")
        .unwrap()
        .with_protocol_range(range);
    tokio::spawn(server.serve());
    paths
}

#[test]
fn ranges_meet_at_the_highest_common_version_or_say_who_is_behind() {
    assert_eq!(Some(2), r(1, 2).highest_common(r(2, 3)));
    assert_eq!(Some(1), r(1, 1).highest_common(r(1, 1)));
    assert_eq!(None, r(1, 1).highest_common(r(2, 3)));
    assert_eq!(Behind::This, r(1, 1).behind(r(2, 3)));
    assert_eq!(Behind::Peer, r(2, 3).behind(r(1, 1)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_current_client_and_daemon_speak_version_two() {
    let dir = tempfile::tempdir().unwrap();
    let paths = daemon(dir.path(), VersionRange::CURRENT);
    assert_eq!(2, Client::connect(&paths).await.unwrap().protocol);
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_ranges_use_the_highest_common_version() {
    let dir = tempfile::tempdir().unwrap();
    let paths = daemon(dir.path(), r(2, 3));
    let c = Client::connect_with_range(&paths, r(1, 2)).await.unwrap();
    assert_eq!(2, c.protocol);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_needs_a_newer_version_is_told_the_daemon_is_behind() {
    let dir = tempfile::tempdir().unwrap();
    let paths = daemon(dir.path(), r(1, 1));
    let err = Client::connect_with_range(&paths, r(2, 3)).await.err().unwrap();
    assert!(
        matches!(err, ClientError::NeedsUpdate { behind: Behind::Peer }),
        "{err:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_only_speaks_older_versions_is_told_it_is_behind() {
    let dir = tempfile::tempdir().unwrap();
    let paths = daemon(dir.path(), r(3, 4));
    let err = Client::connect(&paths).await.err().unwrap();
    assert!(
        matches!(err, ClientError::NeedsUpdate { behind: Behind::This }),
        "{err:?}"
    );
}

/// A service from before these requests stops reading the connection at one it can't read. So they
/// are never sent to it, and the connection stays usable.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_service_is_not_sent_the_requests_it_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let paths = daemon(dir.path(), r(1, 1));
    let c = Client::connect(&paths).await.unwrap();
    let behind = |e: ClientError| {
        assert!(
            matches!(e, ClientError::NeedsUpdate { behind: Behind::Peer }),
            "{e:?}"
        )
    };
    behind(c.preview_progress("p").await.unwrap_err());
    behind(c.cancel_preview("p").await.unwrap_err());
    let added = c.add_drive(
        "p",
        "me@example.com",
        "My Drive/Photos",
        false,
        wasl_proto::Lang::En,
    );
    behind(added.await.unwrap_err());
    c.call::<()>(crate::Request::Preview { id: "p".into() })
        .await
        .unwrap();
}

/// A request this service doesn't know, or one with a value it doesn't know, comes from a newer
/// app. It is answered with words, nothing of what it held is repeated, and the next is answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_this_service_cannot_read_is_answered_and_the_next_one_too() {
    let dir = tempfile::tempdir().unwrap();
    let paths = daemon(dir.path(), VersionRange::CURRENT);
    let token = Token::read(&paths.token()).unwrap();
    let (mut reader, mut writer) = transport::split(transport::connect(&paths).await.unwrap());
    let nonce = auth::nonce().unwrap();
    let hello = json!({"hello": {"version": 1, "nonce": nonce}});
    writer.write(&hello).await.unwrap();
    let theirs: DaemonProof = reader.read().await.unwrap().unwrap();
    let proof = token.proof(auth::CLIENT_ROLE, &theirs.nonce);
    writer.write(&ClientProof { proof }).await.unwrap();
    let _: Value = reader.read().await.unwrap().unwrap();

    let unread = [
        json!({"id": 7, "request": {"op": "from_a_newer_app", "secret": "hunter2"}}),
        json!({"id": 7, "request": {"op": "sync", "id": "p", "trigger": "hunter2"}, "lang": "ar"}),
        json!({"id": 7, "request": {"op": "pairs"}, "lang": "tlh"}),
    ];
    for frame in unread {
        writer.write(&frame).await.unwrap();
        let answer: Value = reader.read().await.unwrap().expect("an answer");
        assert_eq!(Some(7), answer["id"].as_u64(), "{answer}");
        assert_eq!("unsupported", answer["err"]["kind"], "{answer}");
        let entry = &answer["err"]["entry"];
        assert_eq!("daemon.daemon_needs_update", entry["key"], "{answer}");
        let arabic = !entry["text"].as_str().unwrap().is_ascii();
        assert_eq!(frame["lang"] == "ar", arabic, "{answer}");
        assert!(!answer.to_string().contains("hunter2"), "{answer}");
        writer
            .write(&json!({"id": 8, "request": {"op": "pairs"}}))
            .await
            .unwrap();
        let next: Value = reader.read().await.unwrap().expect("the next answer");
        assert_eq!(json!({"id": 8, "ok": null}), next);
    }
}

/// A service that says it can't read a request is one to update, like one that is never asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_cannot_read_a_request_is_behind() {
    struct Behindhand;
    #[async_trait::async_trait]
    impl Handler for Behindhand {
        async fn handle(&self, _: crate::Request) -> Result<Value, RemoteError> {
            let key = "daemon.daemon_needs_update";
            Err(RemoteError::refused(
                crate::ErrorKind::Unsupported,
                key,
                Default::default(),
                "",
            ))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    tokio::spawn(
        Server::bind(&paths, Arc::new(Behindhand), "test")
            .unwrap()
            .serve(),
    );
    let err = Client::connect(&paths).await.unwrap().pairs().await.unwrap_err();
    assert!(
        matches!(err, ClientError::NeedsUpdate { behind: Behind::Peer }),
        "{err:?}"
    );
}

/// A client from before ranges: `{"hello":{"version":1,"nonce":..}}`, then a `Welcome` it reads
/// with only `version` and `protocol`.
#[tokio::test(flavor = "multi_thread")]
async fn a_hand_built_old_client_handshake_is_answered_in_kind() {
    let dir = tempfile::tempdir().unwrap();
    let paths = daemon(dir.path(), VersionRange::CURRENT);
    let token = Token::read(&paths.token()).unwrap();
    let (mut reader, mut writer) = transport::split(transport::connect(&paths).await.unwrap());
    let nonce = auth::nonce().unwrap();
    writer
        .write(&json!({"hello": {"version": 1, "nonce": nonce}}))
        .await
        .unwrap();
    let theirs: DaemonProof = reader.read().await.unwrap().unwrap();
    assert!(token.verify(auth::DAEMON_ROLE, &nonce, &theirs.proof));
    writer
        .write(&ClientProof {
            proof: token.proof(auth::CLIENT_ROLE, &theirs.nonce),
        })
        .await
        .unwrap();
    let welcome: Value = reader.read().await.unwrap().unwrap();
    assert_eq!(
        Some(1),
        welcome["protocol"].as_u64(),
        "an old client compares this with 1"
    );
    assert_eq!(Some("test"), welcome["version"].as_str());
}

/// A daemon from before ranges answers with `{"version":..,"protocol":1}` and no range.
#[tokio::test(flavor = "multi_thread")]
async fn a_current_client_connects_to_a_hand_built_old_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let token = Token::create(&paths.token()).unwrap();
    let mut listener = transport::Listener::bind(&paths).unwrap();
    tokio::spawn(async move {
        let (mut reader, mut writer) = transport::split(listener.accept().await.unwrap());
        let hello: Value = reader.read().await.unwrap().unwrap();
        assert_eq!(
            Some(1),
            hello["hello"]["version"].as_u64(),
            "the lowest version, which an old daemon ignores"
        );
        let nonce = auth::nonce().unwrap();
        writer
            .write(&DaemonProof {
                proof: token.proof(auth::DAEMON_ROLE, hello["hello"]["nonce"].as_str().unwrap()),
                nonce: nonce.clone(),
            })
            .await
            .unwrap();
        let _: ClientProof = reader.read().await.unwrap().unwrap();
        writer
            .write(&json!({"version": "0.3.9", "protocol": 1}))
            .await
            .unwrap();
        let _ = reader.read::<Value>().await;
    });
    let c = Client::connect(&paths).await.unwrap();
    assert_eq!("0.3.9", c.daemon_version);
    assert_eq!(1, c.protocol);
}

/// Answers a client's hello with a proof made with `token`, and says whether the client went on to
/// send its own.
async fn answer_hello(stream: transport::BoxStream, token: &Token) -> bool {
    let (mut reader, mut writer) = transport::split(stream);
    let hello: Value = reader.read().await.unwrap().unwrap();
    writer
        .write(&DaemonProof {
            proof: token.proof(auth::DAEMON_ROLE, hello["hello"]["nonce"].as_str().unwrap()),
            nonce: auth::nonce().unwrap(),
        })
        .await
        .unwrap();
    let proved = reader.read::<ClientProof>().await.ok().flatten().is_some();
    if proved {
        writer
            .write(&json!({"version": "test", "protocol": 2}))
            .await
            .unwrap();
        let _ = reader.read::<Value>().await;
    }
    proved
}

/// A starting service holds the pipe before it writes its token, so a client can have read the
/// last start's token when the service answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_read_the_last_starts_token_asks_again_with_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    Token::create(&paths.token()).unwrap();
    let mut listener = transport::Listener::bind(&paths).unwrap();
    let file = paths.token();
    let service = tokio::spawn(async move {
        let first = listener.accept().await.unwrap();
        let token = Token::create(&file).unwrap();
        let stale = answer_hello(first, &token).await;
        let again = listener.accept().await.unwrap();
        (
            stale,
            tokio::spawn(async move { answer_hello(again, &token).await }),
        )
    });
    let c = Client::connect(&paths).await.unwrap();
    assert_eq!("test", c.daemon_version);
    let (stale, again) = service.await.unwrap();
    assert!(!stale, "nothing was proven to a proof that didn't match");
    drop(c);
    again.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_without_the_token_is_refused_at_once_and_gets_no_proof() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    Token::create(&paths.token()).unwrap();
    let other = Token::create(&dir.path().join("other")).unwrap();
    let mut listener = transport::Listener::bind(&paths).unwrap();
    let impostor = tokio::spawn(async move {
        let proved = answer_hello(listener.accept().await.unwrap(), &other).await;
        (proved, listener)
    });
    let refused = Client::connect(&paths).await.err().unwrap();
    assert!(matches!(refused, ClientError::Untrusted), "{refused:?}");
    let (proved, mut listener) = impostor.await.unwrap();
    assert!(!proved);
    let asked_again = tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept());
    assert!(asked_again.await.is_err(), "it isn't asked again");
}

/// A connection that fails every write with `0`, and has nothing to read.
struct Failing(std::io::ErrorKind);

impl tokio::io::AsyncRead for Failing {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl tokio::io::AsyncWrite for Failing {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Err(self.0.into()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

async fn shaking(stream: impl transport::Duplex + 'static) -> ClientError {
    let dir = tempfile::tempdir().unwrap();
    let token = Token::create(&dir.path().join("token")).unwrap();
    let done = Client::handshake(Box::new(stream), &token, VersionRange::CURRENT).await;
    done.err().unwrap()
}

/// Closing before the proof, however the system says it, is what a starting service does: the
/// client asks again instead of giving up.
#[tokio::test]
async fn a_close_before_the_proof_is_an_early_close_however_it_is_said() {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset, PermissionDenied};
    for kind in [BrokenPipe, ConnectionReset] {
        let e = shaking(Failing(kind)).await;
        assert!(matches!(e, ClientError::NotRunning), "{kind:?}: {e:?}");
    }
    // Gone before the hello was written.
    let (mine, theirs) = tokio::io::duplex(1024);
    drop(theirs);
    let e = shaking(mine).await;
    assert!(matches!(e, ClientError::NotRunning), "{e:?}");
    // Gone in the middle of its proof.
    let (mine, mut theirs) = tokio::io::duplex(1024);
    let cut = tokio::spawn(async move {
        theirs.read_exact(&mut [0]).await.unwrap();
        theirs.write_all(b"{\"proof\":").await.unwrap();
    });
    let e = shaking(mine).await;
    assert!(matches!(e, ClientError::NotRunning), "{e:?}");
    cut.await.unwrap();
    // Any other failure is told as it is.
    let e = shaking(Failing(PermissionDenied)).await;
    assert!(matches!(e, ClientError::Io(_)), "{e:?}");
}

/// A process that holds the pipe and says nothing doesn't keep a client waiting for ever (#194).
#[tokio::test(flavor = "multi_thread")]
async fn a_holder_that_stays_silent_is_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    Token::create(&paths.token()).unwrap();
    let mut listener = transport::Listener::bind(&paths).unwrap();
    let silent = tokio::spawn(async move {
        let held = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
        drop(held);
    });
    let given_up = tokio::time::timeout(std::time::Duration::from_secs(30), Client::connect(&paths))
        .await
        .expect("connect never ended");
    let refused = given_up.err().unwrap();
    assert!(
        matches!(&refused, ClientError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut),
        "{refused:?}"
    );
    silent.abort();
}

/// The token file outlives its service. A command run after a stop says so without a wait.
#[tokio::test]
async fn a_service_that_is_gone_is_said_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    Token::create(&paths.token()).unwrap();
    let began = std::time::Instant::now();
    let refused = Client::connect(&paths).await.err().unwrap();
    assert!(matches!(refused, ClientError::NotRunning), "{refused:?}");
    let took = began.elapsed();
    assert!(took < std::time::Duration::from_millis(500), "it took {took:?}");
}

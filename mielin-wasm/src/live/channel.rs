//! Authenticated, encrypted request/response channel between two nodes.
//!
//! The channel lives within limits of the QUIC implementation below it (oxiquic-transport
//! 0.2): stream data is dropped if a reader falls 64 datagrams behind, and flow-control
//! credit is not resent when it gets lost. Frames are therefore small enough to never
//! fill that queue, and a session moves to a fresh connection long before it would need
//! more credit than a connection starts with. The first frame on the new connection
//! authenticates the move.

use super::LiveError;
use mielin_mesh_wire::transport::{QuicConnection, QuicTransport};
use mielin_mesh_wire::Message;
use oxicrypto_aead::Aes256Gcm;
use oxicrypto_core::Aead;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;

const VERSION: u16 = 1;
const MIN_KEY_BYTES: usize = 32;
/// Largest plaintext frame: about 50 datagrams.
pub(super) const MAX_FRAME: usize = 56 << 10;
/// Frames sent over one connection before moving on, about 14 MiB.
const FRAMES_PER_CONNECTION: u32 = if cfg!(test) { 16 } else { 256 };
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a broken connection may take to be replaced.
const MOVE_GRACE: Duration = Duration::from_secs(2);
const RAW: u8 = 0;
const LZ4: u8 = 1;

pub(super) type MigrationId = [u8; 16];

fn security(what: impl std::fmt::Display) -> LiveError {
    LiveError::Security(what.to_string())
}

fn transport(what: impl std::fmt::Display) -> LiveError {
    LiveError::Transport(what.to_string())
}

pub(super) fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, LiveError> {
    oxicode::encode_to_vec(&oxicode::serde::Compat(value))
        .map_err(|e| LiveError::InvalidState(format!("encoding failed: {e}")))
}

pub(super) fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T, LiveError> {
    let (value, used): (oxicode::serde::Compat<T>, usize) = oxicode::decode_from_slice(data)
        .map_err(|e| LiveError::InvalidState(format!("decoding failed: {e}")))?;
    if used != data.len() {
        return Err(LiveError::InvalidState("trailing data".to_string()));
    }
    Ok(value.0)
}

/// Secret shared by all nodes that may exchange agents.
#[derive(Clone)]
pub struct MigrationKey([u8; 32]);

impl std::fmt::Debug for MigrationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MigrationKey(..)")
    }
}

impl MigrationKey {
    /// Derive the key from at least 32 bytes of random secret. Not suited to passwords.
    pub fn from_secret(secret: &[u8]) -> Result<Self, LiveError> {
        if secret.len() < MIN_KEY_BYTES {
            return Err(security(format!(
                "migration key must have at least {MIN_KEY_BYTES} bytes"
            )));
        }
        Ok(Self(oxicrypto_kdf::hkdf_sha256_extract(
            b"mielin live migration key",
            secret,
        )))
    }

    /// Read the secret from a file, used byte for byte.
    pub fn from_file(path: &Path) -> Result<Self, LiveError> {
        let secret = std::fs::read(path)
            .map_err(|e| security(format!("cannot read {}: {e}", path.display())))?;
        Self::from_secret(&secret)
    }
}

#[derive(Serialize, Deserialize)]
enum Envelope {
    Hello {
        version: u16,
        nonce: [u8; 32],
    },
    HelloAck {
        nonce: [u8; 32],
    },
    Sealed(Vec<u8>),
    /// Like `Sealed`, but moves the session to the connection it arrives on.
    Moved(Vec<u8>),
    /// The peer could not authenticate a frame. Itself unauthenticated, so it may only
    /// ever make a migration fail.
    Rejected,
}

/// A connection that claims to continue a session, with its first sealed frame.
pub(super) type Move = (QuicConnection, Vec<u8>);

/// What a new connection is for.
pub(super) enum Opening {
    Session { id: MigrationId, nonce: [u8; 32] },
    Move { id: MigrationId, sealed: Vec<u8> },
}

/// Read what a new connection is for. Nothing is authenticated at this point.
pub(super) async fn read_opening(
    connection: &QuicConnection,
    timeout: Duration,
) -> Result<Opening, LiveError> {
    match receive_envelope(connection, timeout).await? {
        (id, Envelope::Hello { version, nonce }) if version == VERSION => {
            Ok(Opening::Session { id, nonce })
        }
        (_, Envelope::Hello { version, .. }) => {
            Err(transport(format!("unsupported protocol version {version}")))
        }
        (id, Envelope::Moved(sealed)) => Ok(Opening::Move { id, sealed }),
        _ => Err(transport("expected a handshake")),
    }
}

/// How a frame reached the target.
enum Arrival {
    Here((MigrationId, Envelope)),
    Elsewhere(Move),
}

/// Where the other end of a session is found.
enum Route {
    /// The source opens connections.
    Dial {
        /// Keeps the current connection's socket open.
        endpoint: Box<QuicTransport>,
        target: SocketAddr,
        frames: u32,
    },
    /// The target is handed them.
    Moves(mpsc::Receiver<Move>),
}

/// Open a connection of its own. A transport would hand out the same one again.
async fn dial(target: SocketAddr) -> Result<(QuicTransport, QuicConnection), LiveError> {
    let attempt = async {
        let transport = QuicTransport::new_client_for(target).await?;
        let connection = transport.connect(target).await?;
        Ok::<_, mielin_mesh_wire::WireError>((transport, connection))
    };
    match tokio::time::timeout(DIAL_TIMEOUT, attempt).await {
        Ok(result) => result.map_err(transport),
        Err(_) => Err(transport(format!("no answer from {target}"))),
    }
}

struct Direction {
    key: [u8; 32],
    counter: u64,
}

impl Direction {
    fn nonce(&self) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&self.counter.to_be_bytes());
        nonce
    }
}

/// One session. Frames carry an implicit counter, so replayed, reordered or foreign
/// frames fail authentication.
pub(super) struct SecureChannel {
    connection: QuicConnection,
    route: Route,
    id: MigrationId,
    outgoing: Direction,
    incoming: Direction,
}

async fn send_envelope(
    connection: &QuicConnection,
    id: MigrationId,
    envelope: &Envelope,
) -> Result<(), LiveError> {
    let message = Message::LiveMigration {
        migration_id: id,
        payload: encode(envelope)?,
    };
    connection.send(&message).await.map_err(transport)
}

async fn receive_envelope(
    connection: &QuicConnection,
    timeout: Duration,
) -> Result<(MigrationId, Envelope), LiveError> {
    match tokio::time::timeout(timeout, connection.receive()).await {
        Err(_) => Err(transport("peer stopped answering")),
        Ok(Err(e)) => Err(transport(e)),
        Ok(Ok(Message::LiveMigration {
            migration_id,
            payload,
        })) => Ok((migration_id, decode(&payload)?)),
        Ok(Ok(_)) => Err(transport("unexpected message")),
    }
}

fn random_nonce() -> Result<[u8; 32], LiveError> {
    oxicrypto_rand::random_nonce().map_err(|e| security(format!("no randomness: {e:?}")))
}

impl SecureChannel {
    fn derive(
        connection: QuicConnection,
        route: Route,
        id: MigrationId,
        key: &MigrationKey,
        source_nonce: [u8; 32],
        target_nonce: [u8; 32],
    ) -> Result<Self, LiveError> {
        let salt = [source_nonce, target_nonce].concat();
        let prk = oxicrypto_kdf::hkdf_sha256_extract(&salt, &key.0);
        let direction = |label: &[u8]| -> Result<Direction, LiveError> {
            let mut key = [0u8; 32];
            oxicrypto_kdf::hkdf_sha256_expand(&prk, &[label, &id[..]].concat(), &mut key)
                .map_err(|e| security(format!("key derivation: {e:?}")))?;
            Ok(Direction { key, counter: 0 })
        };
        let to_target = direction(b"mielin source to target")?;
        let to_source = direction(b"mielin target to source")?;
        let (outgoing, incoming) = if matches!(route, Route::Dial { .. }) {
            (to_target, to_source)
        } else {
            (to_source, to_target)
        };
        Ok(Self {
            connection,
            route,
            id,
            outgoing,
            incoming,
        })
    }

    /// Start a session with the node at `target`.
    pub async fn connect(
        target: SocketAddr,
        id: MigrationId,
        key: &MigrationKey,
        timeout: Duration,
    ) -> Result<Self, LiveError> {
        let (endpoint, connection) = dial(target).await?;
        let source_nonce = random_nonce()?;
        let hello = Envelope::Hello {
            version: VERSION,
            nonce: source_nonce,
        };
        send_envelope(&connection, id, &hello).await?;
        let (answered, Envelope::HelloAck { nonce }) =
            receive_envelope(&connection, timeout).await?
        else {
            return Err(transport("unexpected handshake answer"));
        };
        if answered != id {
            return Err(transport("handshake of another migration"));
        }
        let route = Route::Dial {
            endpoint: Box::new(endpoint),
            target,
            frames: 0,
        };
        Self::derive(connection, route, id, key, source_nonce, nonce)
    }

    /// Answer a session opening. Connections the session moves to arrive over `moves`.
    pub async fn accept(
        connection: QuicConnection,
        moves: mpsc::Receiver<Move>,
        id: MigrationId,
        source_nonce: [u8; 32],
        key: &MigrationKey,
    ) -> Result<Self, LiveError> {
        let nonce = random_nonce()?;
        send_envelope(&connection, id, &Envelope::HelloAck { nonce }).await?;
        let route = Route::Moves(moves);
        Self::derive(connection, route, id, key, source_nonce, nonce)
    }

    pub fn id(&self) -> MigrationId {
        self.id
    }

    /// Send a frame, returning the bytes put on the wire.
    pub async fn send<T: Serialize>(&mut self, frame: &T) -> Result<usize, LiveError> {
        let raw = encode(frame)?;
        if raw.len() > MAX_FRAME {
            return Err(LiveError::Limit("frame too large".to_string()));
        }
        let mut plain = Vec::with_capacity(raw.len() + 5);
        match oxiarc_lz4::compress_bytes(&raw) {
            Ok(packed) if packed.len() < raw.len() => {
                plain.push(LZ4);
                plain.extend_from_slice(&(raw.len() as u32).to_le_bytes());
                plain.extend_from_slice(&packed);
            }
            _ => {
                plain.push(RAW);
                plain.extend_from_slice(&raw);
            }
        }
        let sealed = Aes256Gcm
            .seal_to_vec(&self.outgoing.key, &self.outgoing.nonce(), &self.id, &plain)
            .map_err(|_| security("encryption failed"))?;
        self.outgoing.counter += 1;
        let size = sealed.len();
        let mut envelope = Envelope::Sealed(sealed);
        if let Route::Dial {
            endpoint,
            target,
            frames,
        } = &mut self.route
        {
            if *frames == FRAMES_PER_CONNECTION {
                // Everything sent so far was answered, so the old connection is idle.
                let (new_endpoint, connection) = dial(*target).await?;
                std::mem::replace(&mut self.connection, connection).close();
                **endpoint = new_endpoint;
                *frames = 0;
                if let Envelope::Sealed(sealed) = envelope {
                    envelope = Envelope::Moved(sealed);
                }
            }
            *frames += 1;
        }
        send_envelope(&self.connection, self.id, &envelope).await?;
        Ok(size)
    }

    /// Decrypt the next incoming frame. The session only advances if it is authentic.
    fn open(&mut self, sealed: &[u8]) -> Option<Vec<u8>> {
        let nonce = self.incoming.nonce();
        let opened = Aes256Gcm.open_to_vec(&self.incoming.key, &nonce, &self.id, sealed);
        self.incoming.counter += u64::from(opened.is_ok());
        opened.ok()
    }

    async fn arrival(&mut self, timeout: Duration) -> Result<Arrival, LiveError> {
        let here = receive_envelope(&self.connection, timeout);
        let Route::Moves(moves) = &mut self.route else {
            return here.await.map(Arrival::Here);
        };
        tokio::select! {
            Some(moved) = moves.recv() => Ok(Arrival::Elsewhere(moved)),
            result = here => match result {
                Ok(envelope) => Ok(Arrival::Here(envelope)),
                // The source may just have closed the connection to move on.
                Err(e) => match tokio::time::timeout(MOVE_GRACE, moves.recv()).await {
                    Ok(Some(moved)) => Ok(Arrival::Elsewhere(moved)),
                    _ => Err(e),
                },
            },
        }
    }

    async fn next_frame(&mut self, timeout: Duration) -> Result<Vec<u8>, LiveError> {
        const REJECTED: &str = "frame rejected; do both nodes use the same migration key?";
        loop {
            match self.arrival(timeout).await? {
                Arrival::Elsewhere((connection, sealed)) => {
                    // Anyone can claim to continue a session, but only its peer can
                    // produce the next frame.
                    if let Some(plain) = self.open(&sealed) {
                        self.connection = connection;
                        return Ok(plain);
                    }
                }
                Arrival::Here((id, Envelope::Sealed(sealed))) if id == self.id => {
                    if let Some(plain) = self.open(&sealed) {
                        return Ok(plain);
                    }
                    let _ = send_envelope(&self.connection, self.id, &Envelope::Rejected).await;
                    return Err(security(REJECTED));
                }
                Arrival::Here((_, Envelope::Rejected)) => return Err(security(REJECTED)),
                Arrival::Here(_) => return Err(transport("expected an encrypted frame")),
            }
        }
    }

    /// Receive the next frame.
    pub async fn receive<T: DeserializeOwned>(
        &mut self,
        timeout: Duration,
    ) -> Result<T, LiveError> {
        let plain = self.next_frame(timeout).await?;
        let malformed = || LiveError::InvalidState("malformed frame".to_string());
        let (kind, body) = plain.split_first().ok_or_else(malformed)?;
        match *kind {
            RAW => decode(body),
            LZ4 => {
                let (len, packed) = body.split_first_chunk::<4>().ok_or_else(malformed)?;
                let len = u32::from_le_bytes(*len) as usize;
                if len > MAX_FRAME {
                    return Err(malformed());
                }
                let raw = oxiarc_lz4::decompress_bytes(packed, len).map_err(|_| malformed())?;
                if raw.len() != len {
                    return Err(malformed());
                }
                decode(&raw)
            }
            _ => Err(malformed()),
        }
    }

    pub fn close(&self) {
        self.connection.close();
    }
}

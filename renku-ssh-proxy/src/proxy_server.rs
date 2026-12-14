#[cfg(test)]
use crate::activity::REFRESH_WINDOW;
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use crate::Settings;

use crate::activity_timer::ActivityTimer;
use crate::data_services::{AuthResult, Client, SessionAuthorizeResponse};
use crate::ssh_key::{AuthorizedKeys, SessionAuthKey};
use color_eyre::eyre::{OptionExt, Result};
use russh::keys::ssh_key::{HashAlg, PublicKey};
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg};
use russh::server::Server as _;
use russh::{Channel, ChannelId, ChannelMsg, Pty, Sig};
use russh::{client, server};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Creates and runs a proxy server
pub async fn serve_proxy(settings: &Settings) -> Result<()> {
    let token_provider = Arc::new(crate::keycloak::TokenProvider::new(
        &settings.keycloak,
        &settings.data_services_timeout,
    )?);
    let client = Client::new(
        &settings.data_services_url,
        token_provider,
        &settings.data_services_timeout,
    )?;
    let mut ph = ProxyServer::new(client)
        .with_target(settings.target.clone())
        .with_auth_key(settings.session_auth_key.0.clone())
        .with_idle_check(settings.enable_idle_check)
        .with_authorized_keys(settings.authorized_keys.clone());
    let socket = TcpListener::bind(settings.listen).await?;
    let server = ph.run_on_socket(settings.ssh_server_config.clone(), &socket);
    server.await?;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub expected_host_key: Option<PublicKey>,
    pub auth_key: Option<SessionAuthKey>,
}

struct TargetHandler {
    expected_host_key: Option<PublicKey>,
}

impl client::Handler for TargetHandler {
    type Error = color_eyre::eyre::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        use russh::keys::PublicKeyOrCertificate as K;
        match (&self.expected_host_key, server_public_key) {
            // compare key data only: the wire key carries no comment and the pinned key may
            (Some(pk), K::PublicKey { key, .. }) => Ok(key.key_data() == pk.key_data()),
            // host certificates are not expected; only a pinned plain key is accepted
            _ => Ok(false),
        }
    }
}

#[derive(Debug, Clone)]
pub enum SshMsg {
    Data(Vec<u8>),
    Signal(Sig),
    Pty {
        term: String,
        cols: u32,
        rows: u32,
        pixw: u32,
        pixh: u32,
        modes: Vec<(Pty, u32)>,
    },
    Shell,
    Eof,
    Exec(Vec<u8>),
    WindowChange {
        cols: u32,
        rows: u32,
        pixw: u32,
        pixh: u32,
    },
    Subsystem(String),
}

pub struct ProxyServer {
    pub target: Option<Target>,
    client: Arc<Client>,
    auth_key: Option<Arc<PrivateKey>>,
    idle_check: bool,
    authorized_keys: Option<Arc<AuthorizedKeys>>,
}

impl ProxyServer {
    pub fn new(client: Client) -> ProxyServer {
        ProxyServer {
            target: None,
            client: Arc::new(client),
            auth_key: None,
            idle_check: true,
            authorized_keys: None,
        }
    }

    pub fn with_authorized_keys(mut self, ak: Option<AuthorizedKeys>) -> Self {
        match ak {
            None => self.authorized_keys = None,
            Some(k) => self.authorized_keys = Some(Arc::new(k)),
        };
        self
    }

    pub fn with_target(mut self, target: Target) -> Self {
        self.target = Some(target);
        self
    }

    pub fn with_auth_key(mut self, key: Arc<PrivateKey>) -> Self {
        self.auth_key = Some(key);
        self
    }

    pub fn with_idle_check(mut self, flag: bool) -> Self {
        self.idle_check = flag;
        self
    }
}

impl server::Server for ProxyServer {
    type Handler = ProxyHandler;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> ProxyHandler {
        ProxyHandler {
            target: self.target.clone(),
            upstream: None,
            channels: HashMap::new(),
            client: self.client.clone(),
            auth_key: self.auth_key.clone(),
            activity_timer: self.idle_check.then(|| Arc::new(ActivityTimer::new())),
            session_name: None,
            authorized_keys: self.authorized_keys.clone(),
        }
    }

    fn handle_session_error(&mut self, error: <Self::Handler as russh::server::Handler>::Error) {
        let cause = error.downcast_ref::<russh::Error>();
        match cause {
            Some(russh::Error::Disconnect) => log::trace!("Client disconnected: {error:#?}"),
            Some(russh::Error::IO(io_err)) if is_benign_client_disconnect(io_err) => {
                log::trace!("io error (connection reset): {error:#?}")
            }
            Some(c) => {
                log::error!("Session error: {c:?}");
                log::trace!("Session error structure: {error:#?}");
            }
            _ => {
                log::error!("Session error: {error:?}");
                log::trace!("Session error structure: {error:#?}");
            }
        };
    }
}

#[derive(Clone)]
pub struct ProxyHandler {
    pub target: Option<Target>,
    upstream: Option<Arc<client::Handle<TargetHandler>>>,
    channels: HashMap<ChannelId, mpsc::Sender<SshMsg>>,
    client: Arc<Client>,
    auth_key: Option<Arc<PrivateKey>>,
    activity_timer: Option<Arc<ActivityTimer>>,
    session_name: Option<String>,
    authorized_keys: Option<Arc<AuthorizedKeys>>,
}

impl ProxyHandler {
    fn set_session_name<T: AsRef<str>>(&mut self, sn: T) {
        self.session_name = Some(sn.as_ref().to_string());
        if let Some(t) = &mut self.target {
            t.host = sn.as_ref().to_string();
        }
    }

    fn start_timer(&mut self, session: &mut server::Session) {
        let Some(session_name) = &self.session_name else {
            return;
        };
        if let Some(timer) = &self.activity_timer {
            timer.start_timer(session, session_name.clone(), self.client.clone());
        }
    }

    fn touch(&self) {
        if let Some(timer) = &self.activity_timer {
            timer.touch();
        }
    }

    fn remember_shell(&self, channel: ChannelId) {
        if let Some(timer) = &self.activity_timer {
            timer.remember_shell(channel);
        }
    }

    fn forget_shell(&self, channel: ChannelId) {
        if let Some(timer) = &self.activity_timer {
            timer.forget_shell(channel);
        }
    }

    fn set_target_data(&mut self, data: &SessionAuthorizeResponse) -> Result<()> {
        log::debug!("Setting target host from response: {:?}", data);
        if let Some(t) = &mut self.target {
            t.host = data.target_host.clone();
            t.port = data.target_port;
            t.user = data.target_user.clone();
            if let Some(k) = &data.auth_key_priv {
                t.auth_key = Some(k.load_as_secret_key()?);
            }
            if let Some(k) = &data.host_key_pub {
                t.expected_host_key = Some(k.load_as_public_key()?);
            }
        }
        Ok(())
    }

    async fn connect_target(&mut self) -> Result<Arc<client::Handle<TargetHandler>>> {
        if let Some(h) = &self.upstream {
            return Ok(h.clone());
        }
        log::debug!("Connecting to target host: {:?}", self.target);
        let target = self
            .target
            .clone()
            .ok_or_eyre("No session target host available")?;
        let config = Arc::new(client::Config::default());
        let mut handle = russh::client::connect(
            config,
            (target.host.as_str(), target.port),
            TargetHandler {
                expected_host_key: target.expected_host_key,
            },
        )
        .await?;
        log::debug!(
            "Connected to target {}. Continue with authentication",
            target.host
        );
        let auth_key = match target.auth_key {
            Some(pk) => pk.0,
            None => self
                .auth_key
                .clone()
                .ok_or_eyre("no session auth key configured")?,
        };
        let hash_alg = handle.best_supported_rsa_hash().await?.flatten();
        let auth = handle
            .authenticate_publickey(&target.user, PrivateKeyWithHashAlg::new(auth_key, hash_alg))
            .await?;
        if !auth.success() {
            color_eyre::eyre::bail!("proxy failed to authenticate to session host: {:?}", &auth);
        }

        let handle = Arc::new(handle);
        self.upstream = Some(handle.clone());
        Ok(handle)
    }

    async fn forward(&self, channel: &ChannelId, msg: SshMsg) -> Result<()> {
        if let Some(tx) = self.channels.get(channel) {
            let result = tx.send(msg).await;
            if let Err(err) = result {
                log::error!("Error forwarding ssh message: {:?}", err);
            }
        } else {
            log::warn!("No channel available for {:?}", channel);
        }
        Ok(())
    }

    fn is_allowed_forward_target(host: &str) -> bool {
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }
}

impl server::Handler for ProxyHandler {
    type Error = color_eyre::eyre::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        verified: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth> {
        let public_key = verified.public_key;
        if self.target.is_none() || user.trim().is_empty() {
            log::warn!("No target host set!");
            return Ok(server::Auth::reject());
        }

        // if authorized_keys is present, check it
        if let Some(ak) = self.authorized_keys.as_deref() {
            log::debug!("Checking authorized_keys file");
            if !ak.is_authorized(public_key) {
                log::info!("Public key not in authorized key file");
                return Ok(server::Auth::reject());
            }
        }

        // The username is the session name
        log::debug!("Setting session name to {user}");
        self.set_session_name(user);
        match self.client.authorize_session(public_key, user).await {
            Ok(AuthResult {
                success: true,
                target_data,
            }) => {
                log::info!("Auth successful");
                if let Some(target) = &target_data {
                    self.set_target_data(target)?;
                }
                Ok(server::Auth::Accept)
            }
            Ok(AuthResult { success: false, .. }) => {
                log::warn!(
                    "Auth failed for {}",
                    public_key.fingerprint(HashAlg::Sha256)
                );
                Ok(server::Auth::reject())
            }
            Err(err) => {
                log::error!("Error obtaining authorization from data-services: {}", err);
                Ok(server::Auth::reject())
            }
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        session: &mut server::Session,
    ) -> Result<()> {
        self.start_timer(session);
        log::debug!("Entering channel_open_session");
        let client_id = channel.id();
        let upstream = self.connect_target().await?;
        let up_channel = upstream.channel_open_session().await?;
        let (tx, rx) = mpsc::channel::<SshMsg>(64);
        self.channels.insert(client_id, tx);
        log::debug!(
            "Connected. Open ssh session to target host: {:?} on channel {}",
            self.target,
            client_id
        );

        let serve_handle = session.handle();
        tokio::spawn(proxy_channel(up_channel, rx, serve_handle, client_id));
        reply.accept().await;

        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut server::Session,
    ) -> Result<()> {
        let reply = crate::activity::is_terminal_reply(data);
        if !reply {
            self.touch();
        }
        log::debug!("Sending data... {} bytes, reply={}", data.len(), reply);
        self.forward(&channel, SshMsg::Data(data.to_vec())).await
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.touch();
        log::debug!("Requesting shell...");
        self.remember_shell(channel);
        let _ = self.forward(&channel, SshMsg::Shell).await;
        session.channel_success(channel)?;
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut server::Session,
    ) -> Result<()> {
        log::debug!("Sending eof...");
        self.forget_shell(channel);
        self.forward(&channel, SshMsg::Eof).await
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut server::Session,
    ) -> Result<()> {
        log::debug!("Remove channel {} on channel_close...", channel);
        self.channels.remove(&channel);
        self.forget_shell(channel);
        Ok(())
    }

    async fn signal(
        &mut self,
        channel: ChannelId,
        sig: Sig,
        _session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        log::debug!("Sending signal {:?}...", sig);
        self.forward(&channel, SshMsg::Signal(sig)).await
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> Result<()> {
        log::debug!("Sending exec...");
        self.forward(&channel, SshMsg::Exec(data.to_vec())).await?;
        session.channel_success(channel)?;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        modes: &[(russh::Pty, u32)],
        _session: &mut server::Session,
    ) -> Result<()> {
        self.touch();
        log::debug!("Sending pty request...");
        self.remember_shell(channel);
        self.forward(
            &channel,
            SshMsg::Pty {
                term: term.to_string(),
                cols: col_width,
                rows: row_height,
                pixw: pix_width,
                pixh: pix_height,
                modes: modes.to_vec(),
            },
        )
        .await
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        session: &mut server::Session,
    ) -> Result<()> {
        log::debug!("Sending window_change request...");
        self.forward(
            &channel,
            SshMsg::WindowChange {
                cols: col_width,
                rows: row_height,
                pixw: pix_width,
                pixh: pix_height,
            },
        )
        .await?;
        session.channel_success(channel)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> Result<()> {
        log::debug!("Sending subsystem request...");
        self.forward(&channel, SshMsg::Subsystem(name.to_string()))
            .await?;
        session.channel_success(channel)?;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        originator_address: &str,
        originator_port: u32,
        reply: server::ChannelOpenHandle,
        session: &mut server::Session,
    ) -> Result<()> {
        self.start_timer(session);
        if ProxyHandler::is_allowed_forward_target(host_to_connect) {
            let client_id = channel.id();
            log::debug!(
                "Open direct tcpip channel ({}) to {}:{}...",
                client_id,
                host_to_connect,
                port_to_connect
            );
            let upstream = self.connect_target().await?;
            let up_channel_r = upstream
                .channel_open_direct_tcpip(
                    host_to_connect,
                    port_to_connect,
                    originator_address,
                    originator_port,
                )
                .await;
            match up_channel_r {
                Ok(up_channel) => {
                    let (tx, rx) = mpsc::channel::<SshMsg>(64);
                    self.channels.insert(client_id, tx);

                    let serve_handle = session.handle();
                    tokio::spawn(proxy_channel(up_channel, rx, serve_handle, client_id));

                    reply.accept().await;
                }
                Err(russh::Error::ChannelOpenFailure(cause)) => {
                    log::info!(
                        "Attempt to forward to port {} failed: {:?}",
                        port_to_connect,
                        cause
                    );
                    reply.reject(cause).await;
                }
                Err(err) => {
                    log::info!(
                        "Attempt to forward to port {} failed: {}",
                        port_to_connect,
                        err
                    );
                    reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
                }
            }
        } else {
            log::info!(
                "Don't allow forwarding to non-local host {}",
                host_to_connect
            );
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
        }
        Ok(())
    }
}

/// IO errors that indicate the client went away without a clean shutdown and
/// are not worth an error log. Add new such kinds here as they are found.
fn is_benign_client_disconnect(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof
    )
}

/// Forwards ssh messages received from the channel to the client handler.
async fn proxy_channel(
    mut up: Channel<client::Msg>,
    mut rx: mpsc::Receiver<SshMsg>,
    client: server::Handle,
    client_id: ChannelId,
) {
    loop {
        tokio::select! {
            cmd = rx.recv() => {
                log::trace!("Received ssh-msg {:?}, sending upstream...", cmd);
                match cmd {
                    Some(SshMsg::Data(data)) => {
                        let _ = up.data(&data[..]).await;
                    }
                    Some(SshMsg::Pty{term, cols, rows, pixh, pixw, modes}) => {
                        let _ = up.request_pty(true, &term, cols, rows, pixw, pixh, &modes).await;
                    }
                    Some(SshMsg::Signal(sig)) => {
                        let _ = up.signal(sig).await;
                    }
                    Some(SshMsg::Shell) => {
                        let _ = up.request_shell(true).await;
                    }
                    Some(SshMsg::Eof) => {
                        let _ = up.eof().await;
                    }
                    Some(SshMsg::Exec(cmd)) => {
                        let _ = up.exec(true, cmd).await;
                    }
                    Some(SshMsg::WindowChange { cols, rows, pixw, pixh }) => {
                        let _ = up.window_change(cols, rows, pixw, pixh).await;
                    }
                    Some(SshMsg::Subsystem(name)) => {
                        let _ = up.request_subsystem(true, name).await;
                    }
                    None => {
                        let _ = up.eof().await;
                        let _ = up.close().await;
                        break;
                    }
                }
            },

            msg = up.wait() => {
                log::trace!("Received msg from upstream, send to local client: {:?}", msg);
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        let _ = client.data(client_id, data).await;
                    }
                    Some(ChannelMsg::ExtendedData { data, ext }) => {
                        let _ = client.extended_data(client_id,ext, data).await;
                    },
                    Some(ChannelMsg::Eof) => {
                        let _ = client.eof(client_id).await;
                    },
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        let _ = client.exit_status_request(client_id, exit_status).await;
                    },
                    Some(ChannelMsg::Close) => {
                        let _ = client.close(client_id).await;
                        break;
                    },
                    None => {
                        let _ = client.close(client_id).await;
                        break;
                    },
                    Some(msg) => {
                        log::warn!("No upstream message handler available for {:?}", msg);
                    }
                }
            },
        }
    }
}

impl Drop for ProxyHandler {
    fn drop(&mut self) {
        log::trace!("Closing client. Clear all channels");
        if let Some(timer) = &self.activity_timer {
            timer.shutdown();
        }
        self.channels.clear();
    }
}

#[test]
fn test_with_idle_check_false_sets_none() {
    let mut template = test_handler().with_idle_check(false);
    let handler = template.new_client(None);
    assert!(handler.activity_timer.is_none())
}

#[test]
fn test_forward_allow_host() {
    assert!(ProxyHandler::is_allowed_forward_target("localhost"));
    assert!(ProxyHandler::is_allowed_forward_target("127.0.0.1"));
    assert!(ProxyHandler::is_allowed_forward_target("::1"));

    assert!(!ProxyHandler::is_allowed_forward_target("google.com"));
    assert!(!ProxyHandler::is_allowed_forward_target("80.17.21.131"));
}

#[tokio::test]
async fn test_check_server_key_pins_expected_and_rejects_other() {
    use russh::client::Handler as _;
    use russh::keys::ssh_key::PublicKey;
    // the pinned key is loaded from a .pub file and carries a comment; the key presented on the
    // wire has none, so the comparison must ignore comments
    let pinned = PublicKey::from_openssh(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHSWqeaS0b8NVxqu8dzb3fXmQzH/Kd5ClsYNMrXA9E+I pinned-comment",
    )
    .unwrap();
    let presented = PublicKey::from_openssh(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHSWqeaS0b8NVxqu8dzb3fXmQzH/Kd5ClsYNMrXA9E+I",
    )
    .unwrap();
    let other = PublicKey::from_openssh(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAII+9SqY9JGLCxxsjnsNJKtwwNVYjjfd1VTHXHNZ/truJ t2",
    )
    .unwrap();
    let mut handler = TargetHandler {
        expected_host_key: Some(pinned),
    };
    assert!(handler.check_server_key(&presented.into()).await.unwrap());
    assert!(!handler.check_server_key(&other.into()).await.unwrap());
}

#[tokio::test]
async fn test_check_server_key_fails_closed_without_pin() {
    use russh::client::Handler as _;
    use russh::keys::ssh_key::PublicKey;
    let key = PublicKey::from_openssh(
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHSWqeaS0b8NVxqu8dzb3fXmQzH/Kd5ClsYNMrXA9E+I t1",
    )
    .unwrap();
    let mut handler = TargetHandler {
        expected_host_key: None,
    };
    assert!(!handler.check_server_key(&key.into()).await.unwrap());
}

#[cfg(test)]
fn test_handler() -> ProxyServer {
    let provider = Arc::new(
        crate::keycloak::TokenProvider::new(
            &crate::keycloak::KeycloakSettings {
                url: "http://127.0.0.1:1/auth/".to_string(),
                realm: "test".to_string(),
                client_id: "ssh-proxy".to_string(),
                client_secret: "s".to_string(),
            },
            &Duration::from_secs(1),
        )
        .unwrap(),
    );
    let client = Client::new("http://127.0.0.1:1", provider, &Duration::from_secs(1)).unwrap();
    ProxyServer::new(client)
}

#[tokio::test(start_paused = true)]
async fn test_touch_signals_only_after_the_window() {
    let mut template = test_handler();
    let handler = template.new_client(None);
    let timer = handler.activity_timer.as_ref().unwrap();

    assert!(!timer.is_active(REFRESH_WINDOW), "no input yet");

    timer.touch();
    assert!(timer.is_active(REFRESH_WINDOW));
    tokio::time::timeout(Duration::from_millis(50), timer.notified())
        .await
        .expect("opening the window signals");
    timer.touch();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), timer.notified())
            .await
            .is_err(),
        "input inside the window does not signal"
    );
    tokio::time::advance(REFRESH_WINDOW).await;
    assert!(!timer.is_active(REFRESH_WINDOW));

    timer.touch();
    tokio::time::timeout(Duration::from_millis(50), timer.notified())
        .await
        .expect("input after the window signals again");
}

#[tokio::test(start_paused = true)]
async fn test_connections_do_not_share_activity() {
    let mut template = test_handler();
    let first = template.new_client(None);
    let first_timer = first.activity_timer.as_ref().unwrap();
    let second = template.new_client(None);
    let second_timer = second.activity_timer.as_ref().unwrap();
    assert!(!Arc::ptr_eq(first_timer, second_timer));

    assert!(!first_timer.is_active(REFRESH_WINDOW));
    assert!(!second_timer.is_active(REFRESH_WINDOW));

    first_timer.touch();
    tokio::time::timeout(Duration::from_millis(50), first_timer.notified())
        .await
        .expect("the first connection signals");
    assert!(
        first_timer.is_active(REFRESH_WINDOW),
        "the first connection has its own window"
    );
    assert!(
        !second_timer.is_active(REFRESH_WINDOW),
        "the second connection starts closed"
    );
    second_timer.touch();
    tokio::time::timeout(Duration::from_millis(50), second_timer.notified())
        .await
        .expect("the second connection starts its own window");

    drop(first);
    assert!(
        second_timer.is_alive(),
        "closing one connection must not mark another dead"
    );
}

#[tokio::test]
async fn test_drop_marks_the_connection_dead() {
    let mut template = test_handler();
    let handler = template.new_client(None);
    let timer = Arc::clone(handler.activity_timer.as_ref().unwrap());
    drop(handler);
    assert!(!timer.is_alive());
    tokio::time::timeout(Duration::from_millis(100), timer.notified())
        .await
        .expect("drop wakes the refresh task");
}

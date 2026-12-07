use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::time::Duration;

use crate::Settings;
use crate::data_services::Client;
use color_eyre::eyre::{OptionExt, Result};
use russh::keys::ssh_key::{HashAlg, PublicKey};
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg};
use russh::server::Server as _;
use russh::{Channel, ChannelId, ChannelMsg, Pty, Sig};
use russh::{client, server};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Creates and runs a proxy server
pub async fn serve_proxy(settings: &Settings) -> Result<()> {
    let token_provider = Arc::new(crate::keycloak::TokenProvider::new(
        &settings.keycloak,
        &settings.data_services_timeout,
    )?);
    let client = Client::new(
        &settings.secret_service_url,
        &settings.data_services_url,
        token_provider,
        &settings.data_services_timeout,
    )?;
    let mut ph = ProxyHandler::new(client)
        .with_target(settings.target.clone())
        .with_auth_key(settings.session_auth_key.0.clone());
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
        match &self.expected_host_key {
            // compare key data only: the key received from the server carries no comment,
            // the pinned key may carry one, and a certificate authenticates its embedded key.
            Some(pk) => Ok(server_public_key.public_key().key_data() == pk.key_data()),
            None => Ok(false),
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

struct ClientAlerts {
    handle: server::Handle,
    upstream: Arc<client::Handle<TargetHandler>>,
}

impl ClientAlerts {
    /// Runs `command` in the session and waits for it to finish.
    async fn exec(&self, command: String) -> Result<Option<u32>> {
        let mut channel = self.upstream.channel_open_session().await?;
        channel.exec(true, command).await?;
        let mut status = None;
        while let Some(msg) = channel.wait().await {
            if let ChannelMsg::ExitStatus { exit_status } = msg {
                status = Some(exit_status);
            }
        }
        Ok(status)
    }
}

/// Like `wall`: writes `text` to every pty in the session. VS Code terminals are ptys inside the
/// session that never cross the proxy, and ssh shells get one from the session's sshd. Each write
/// is backgrounded so a terminal that does not read cannot block the others. Terminals a tmux
/// client draws on are skipped: the pane inside already gets the text.
/// shortcut: only sees tmux on its default socket, add `screen` etc. if users hit doubles.
fn pty_warning_command(text: &str) -> String {
    let quoted = format!("'{}'", text.replace('\'', r"'\''"));
    format!(
        "skip=\" $(tmux list-clients -F '#{{client_tty}}' 2>/dev/null | tr '\\n' ' ')\"; \
         for t in /dev/pts/[0-9]*; do case \"$skip\" in *\" $t \"*) continue;; esac; \
         [ -w \"$t\" ] && printf '%s' {quoted} > \"$t\" & done 2>/dev/null"
    )
}

impl crate::timer::SessionAlerts for ClientAlerts {
    async fn warn(&self, text: &str) {
        let command = pty_warning_command(text);
        match tokio::time::timeout(std::time::Duration::from_secs(10), self.exec(command)).await {
            Ok(Ok(status)) => log::debug!("Idle warning written to the session ptys: {status:?}"),
            Ok(Err(err)) => log::warn!("Could not write the idle warning: {err:#}"),
            Err(_) => log::warn!("Writing the idle warning timed out"),
        }
    }

    async fn disconnect(&self, reason: &str) {
        let _ = self
            .handle
            .disconnect(
                russh::Disconnect::ByApplication,
                reason.to_string(),
                String::new(),
            )
            .await;
    }
}

#[derive(Clone)]
pub struct ProxyHandler {
    pub target: Option<Target>,
    upstream: Option<Arc<client::Handle<TargetHandler>>>,
    channels: HashMap<ChannelId, mpsc::Sender<SshMsg>>,
    client: Arc<Client>,
    auth_key: Option<Arc<PrivateKey>>,
    activity_notify: Arc<Notify>,
    // Used to shut down the background activity tracking when the SSH connection is closed.
    connection: CancellationToken,
    timer_started: Arc<AtomicBool>,
    /// Whether the client got as far as SSH authentication. Kubelet TCP probes connect and close
    /// without ever doing so; this keeps them out of the debug logs.
    auth_attempted: bool,
}

impl ProxyHandler {
    pub fn new(client: Client) -> Self {
        Self {
            target: None,
            upstream: None,
            channels: HashMap::new(),
            client: Arc::new(client),
            auth_key: None,
            activity_notify: Arc::new(Notify::new()),
            connection: CancellationToken::new(),
            timer_started: Arc::new(AtomicBool::new(false)),
            auth_attempted: false,
        }
    }

    pub fn with_target(mut self, target: Target) -> Self {
        self.target = Some(target);
        self
    }

    pub fn with_auth_key(mut self, key: Arc<PrivateKey>) -> Self {
        self.auth_key = Some(key);
        self
    }

    fn set_target_host<T: AsRef<str>>(&mut self, host: T) {
        if let Some(t) = &mut self.target {
            t.host = host.as_ref().to_string();
        }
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
        let auth_key = self
            .auth_key
            .clone()
            .ok_or_eyre("no session auth key configured")?;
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

    fn touch(&self) {
        self.activity_notify.notify_one();
    }

    /// A tunnel-only connection (`ssh -N -L`) never opens a session channel, so a timer started
    /// from `channel_open_session` would miss keepalive, warning and close.
    async fn start_timer(&mut self, session: &mut server::Session) {
        if self.timer_started.load(Ordering::Relaxed) {
            return;
        }
        let Some(host) = self.target.as_ref().map(|t| t.host.clone()) else {
            return;
        };
        // The warning is written from inside the session, so the timer needs the upstream link.
        let upstream = match self.connect_target().await {
            Ok(upstream) => upstream,
            Err(err) => {
                log::warn!("Not starting the idle timer for {host}: {err:#}");
                return;
            }
        };
        self.timer_started.store(true, Ordering::Relaxed);
        crate::timer::spawn_timer(
            self.client.clone(),
            host,
            self.activity_notify.clone(),
            self.connection.clone(),
            Arc::new(ClientAlerts {
                handle: session.handle(),
                upstream,
            }),
        );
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
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth> {
        self.auth_attempted = true;
        let public_key = key.public_key;
        if self.target.is_none() || user.trim().is_empty() {
            log::warn!("No target host set!");
            return Ok(server::Auth::reject());
        }
        // The username is the session hostname
        log::debug!("Setting target host to {user}");
        self.set_target_host(user);
        match self.client.authorize_session(public_key, user).await {
            Ok(true) => {
                log::info!("Auth successful");
                Ok(server::Auth::Accept)
            }
            Ok(false) => {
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
        self.start_timer(session).await;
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
        let reply =
            crate::activity::is_terminal_reply(data) || crate::activity::is_vscode_heartbeat(data);
        if !reply {
            // No content: the size, and the VS Code message body sizes, show what kept a
            // session active. `log` only decodes when trace is enabled.
            log::trace!(
                "Input on channel {channel}: {} bytes, VS Code body sizes {:?}",
                data.len(),
                crate::activity::vscode_body_lens(data),
            );
            self.touch();
        }
        // The log below will trigger for every key press and if left is really chatty.
        log::trace!("Sending data... {} bytes, reply={}", data.len(), reply);
        self.forward(&channel, SshMsg::Data(data.to_vec())).await
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.touch();
        log::debug!("Requesting shell...");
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
        self.forward(&channel, SshMsg::Eof).await
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut server::Session,
    ) -> Result<()> {
        log::debug!("Remove channel {} on channel_close...", channel);
        self.channels.remove(&channel);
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
        self.start_timer(session).await;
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

impl server::Server for ProxyHandler {
    type Handler = Self;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        let mut client = self.clone();
        client.activity_notify = Arc::new(Notify::new());
        client.connection = CancellationToken::new();
        client.timer_started = Arc::new(AtomicBool::new(false));
        client.auth_attempted = false;
        client
    }
    fn handle_session_error(&mut self, error: <Self::Handler as russh::server::Handler>::Error) {
        let cause = error.downcast_ref::<russh::Error>();
        match cause {
            // Kubelet TCP probes close with an RST (ConnectionReset), older ones with a FIN
            // (UnexpectedEof), and some end up as a Disconnect. A client whose network drops looks
            // the same; none is an error. Trace, so probes stay out of the debug logs: the handler's
            // Drop still logs at debug for connections that got as far as authentication.
            Some(russh::Error::Disconnect) => log::trace!("Client disconnected"),
            Some(russh::Error::IO(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                log::trace!(
                    "Connection closed without a disconnect message (probe or dropped client): {:?}",
                    err.kind()
                );
            }
            _ => log::error!("Session error: {error:#?}"),
        }
    }
}

impl Drop for ProxyHandler {
    fn drop(&mut self) {
        if self.auth_attempted {
            let host = self.target.as_ref().map_or("<none>", |t| t.host.as_str());
            log::debug!("Closing the connection to session {host}. Clear all channels");
        } else {
            log::trace!("Closing a connection that never authenticated (likely a health probe)");
        }
        self.connection.cancel();
        self.channels.clear();
    }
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
    let presented = russh::keys::PublicKeyOrCertificate::from(presented);
    let other = russh::keys::PublicKeyOrCertificate::from(other);
    assert!(handler.check_server_key(&presented).await.unwrap());
    assert!(!handler.check_server_key(&other).await.unwrap());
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
    let key = russh::keys::PublicKeyOrCertificate::from(key);
    assert!(!handler.check_server_key(&key).await.unwrap());
}

#[cfg(test)]
fn test_handler() -> ProxyHandler {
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
    let client = Client::new(
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
        provider,
        &Duration::from_secs(1),
    )
    .unwrap();
    ProxyHandler::new(client)
}

#[tokio::test(start_paused = true)]
async fn test_every_touch_signals_the_timer() {
    // Throttling touches to one per window is the timer's job, not the handler's.
    let mut template = test_handler();
    let handler = template.new_client(None);
    let notify = handler.activity_notify.clone();
    handler.touch();
    tokio::time::timeout(Duration::from_millis(50), notify.notified())
        .await
        .expect("the first input signals");
    handler.touch();
    tokio::time::timeout(Duration::from_millis(50), notify.notified())
        .await
        .expect("input inside the window signals too");
}

#[tokio::test(start_paused = true)]
async fn test_connections_do_not_share_activity() {
    let mut template = test_handler();
    let first = template.new_client(None);
    let second = template.new_client(None);
    let first_notify = first.activity_notify.clone();
    first.touch();
    tokio::time::timeout(Duration::from_millis(50), first_notify.notified())
        .await
        .expect("the first connection signals");
    second.touch();
    tokio::time::timeout(Duration::from_millis(50), second.activity_notify.notified())
        .await
        .expect("the second connection starts its own window");
    assert!(!Arc::ptr_eq(&first_notify, &second.activity_notify));
    drop(first);
    assert!(
        !second.connection.is_cancelled(),
        "closing one connection must not mark another dead"
    );
}

#[tokio::test]
async fn test_drop_marks_the_connection_dead() {
    let mut template = test_handler();
    let handler = template.new_client(None);
    let connection = handler.connection.clone();
    drop(handler);
    assert!(connection.is_cancelled());
}

#[test]
fn test_pty_warning_command_skips_tmux_clients_and_quotes() {
    let dir = std::env::temp_dir().join(format!("pty-warning-{}", std::process::id()));
    let pts = dir.join("pts");
    std::fs::create_dir_all(&pts).unwrap();
    for name in ["0", "1", "ptmx"] {
        std::fs::write(pts.join(name), "").unwrap();
    }
    let pts = pts.to_str().unwrap();
    // a fake tmux whose only client draws on pts/0
    let tmux = dir.join("tmux");
    std::fs::write(&tmux, format!("#!/bin/sh\necho {pts}/0\n")).unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&tmux)
        .status()
        .unwrap();

    let text = "it's \"$(touch pwned)\"\r\n";
    let command = pty_warning_command(text).replace("/dev/pts", pts);
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let status = std::process::Command::new("sh")
        .args(["-c", &format!("{command}; wait")])
        .current_dir(&dir)
        .env("PATH", path)
        .status()
        .unwrap();
    assert!(status.success());

    let read = |name: &str| std::fs::read_to_string(format!("{pts}/{name}")).unwrap();
    assert_eq!(read("0"), "", "the tmux client terminal is skipped");
    assert_eq!(read("1"), text, "the pane gets the text verbatim");
    assert_eq!(read("ptmx"), "");
    assert!(!dir.join("pwned").exists(), "the text is not run");
    std::fs::remove_dir_all(&dir).unwrap();
}

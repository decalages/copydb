//! Opening a database, through an SSH tunnel when configured.

use anyhow::{Context as _, Result, anyhow, ensure};
use mysql_async::{Conn, Opts, OptsBuilder, SslOpts, prelude::*};

use crate::{
    config::{Connection, Tls},
    tunnel::Tunnel,
};

/// Seconds a server waits for a client that is busy with the other side.
const PATIENCE: u32 = 3600;

/// A reachable database. Dropping it closes the tunnel.
pub struct Database {
    opts: Opts,
    _tunnel: Option<Tunnel>,
}

impl Database {
    pub async fn open(connection: &Connection, password: Option<&str>) -> Result<Self> {
        ensure!(!connection.database.is_empty(), "no database is chosen for “{}”", connection.name);
        Self::open_server(connection, password).await
    }

    /// Like `open`, but the connection does not need to name a database.
    async fn open_server(connection: &Connection, password: Option<&str>) -> Result<Self> {
        // Possible after an import, as other clients do not need one.
        ensure!(!connection.user.is_empty(), "the connection “{}” has no user yet", connection.name);
        let tunnel = match &connection.ssh {
            Some(ssh) => Some(Tunnel::open(ssh, &connection.host, connection.port).await?),
            None => None,
        };
        let (host, port) = match &tunnel {
            Some(tunnel) => ("127.0.0.1".to_string(), tunnel.local_port),
            None => (connection.host.clone(), connection.port),
        };
        let ssl = match connection.tls {
            Tls::Off => None,
            Tls::Unverified => Some(
                SslOpts::default()
                    .with_danger_accept_invalid_certs(true)
                    .with_danger_skip_domain_validation(true),
            ),
            // Behind a tunnel the address is local, but the certificate names the server.
            Tls::Verified => {
                Some(SslOpts::default().with_danger_tls_hostname_override(Some(connection.host.clone())))
            }
        };
        let opts = OptsBuilder::default()
            .ip_or_hostname(host)
            .tcp_port(port)
            // The driver otherwise reconnects to loopback addresses through the
            // *local* MySQL socket, which behind a tunnel is another server.
            .prefer_socket(false)
            .user(Some(&connection.user))
            .pass(password)
            .db_name(Some(&connection.database).filter(|name| !name.is_empty()))
            .ssl_opts(ssl)
            .setup(vec![
                "SET NAMES utf8mb4".to_string(),
                // UTC on both sides keeps TIMESTAMP values exact.
                "SET time_zone = '+00:00'".to_string(),
                format!(
                    "SET SESSION net_read_timeout = {PATIENCE}, net_write_timeout = {PATIENCE}, \
                     wait_timeout = {PATIENCE}"
                ),
            ]);
        Ok(Self { opts: opts.into(), _tunnel: tunnel })
    }

    pub async fn connect(&self) -> Result<Conn> {
        Conn::new(self.opts.clone()).await.map_err(|error| match error {
            // The server's own message, such as "Access denied for user …".
            mysql_async::Error::Server(error) => anyhow!("{}", error.message),
            error => anyhow!(error).context("cannot connect to MySQL"),
        })
    }

    /// A session the server itself refuses to write in.
    pub async fn connect_read_only(&self) -> Result<Conn> {
        let mut conn = self.connect().await?;
        conn.query_drop("SET SESSION TRANSACTION READ ONLY").await?;
        // Keeps SHOW CREATE TABLE output in its standard form.
        conn.query_drop("SET SESSION sql_mode = ''").await?;
        Ok(conn)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableInfo {
    pub name: String,
    /// An estimate from the server's statistics.
    pub rows: u64,
    pub bytes: u64,
}

pub async fn list_tables(conn: &mut Conn) -> Result<Vec<TableInfo>> {
    conn.query_map(
        "SELECT table_name, CAST(COALESCE(table_rows, 0) AS UNSIGNED), \
                CAST(COALESCE(data_length, 0) + COALESCE(index_length, 0) AS UNSIGNED) \
         FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_type = 'BASE TABLE' \
         ORDER BY table_name",
        |(name, rows, bytes)| TableInfo { name, rows, bytes },
    )
    .await
    .context("cannot list the tables")
}

/// The databases this user can see, without the server's own.
async fn list_databases(conn: &mut Conn) -> Result<Vec<String>> {
    conn.query(
        "SELECT schema_name FROM information_schema.schemata \
         WHERE LOWER(schema_name) NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') \
         ORDER BY schema_name",
    )
    .await
    .context("cannot list the databases")
}

pub struct ServerCheck {
    pub version: String,
    pub found: Found,
}

pub enum Found {
    Tables(Vec<TableInfo>),
    /// When the connection does not name a database.
    Databases(Vec<String>),
}

/// Opens the connection as a job would, without changing anything.
pub async fn check(connection: &Connection, password: Option<&str>) -> Result<ServerCheck> {
    let database = Database::open_server(connection, password).await?;
    let mut conn = database.connect_read_only().await?;
    let version = conn.query_first("SELECT VERSION()").await?.unwrap_or_default();
    let found = if connection.database.is_empty() {
        Found::Databases(list_databases(&mut conn).await?)
    } else {
        Found::Tables(list_tables(&mut conn).await?)
    };
    conn.disconnect().await.ok();
    Ok(ServerCheck { version, found })
}

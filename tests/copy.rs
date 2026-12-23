//! Runs against real servers; see `scripts/test-servers.sh`. Each test uses
//! databases of its own, so they can run at the same time.

use std::{collections::BTreeMap, sync::Mutex};

use chrono::Local;
use copydb::{
    config::{BackupFolder, Connection, Destination, Job, Outcome, SshTunnel, TableMode, Tls},
    copy::{self, Endpoint, Event, Request, Summary, Target},
    db::{self, Database, Found},
    schedule::Schedule,
};
use mysql_async::{Conn, prelude::*};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn variable(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set; see scripts/test-servers.sh"))
}

fn connection(port_variable: &str, database: &str) -> Connection {
    Connection {
        id: Uuid::new_v4(),
        name: database.into(),
        host: "127.0.0.1".into(),
        port: variable(port_variable).parse().unwrap(),
        user: "copydb".into(),
        database: database.into(),
        tls: Tls::Off,
        ssh: None,
        writable: false,
    }
}

async fn open(connection: &Connection) -> Conn {
    let password = variable("COPYDB_TEST_PASSWORD");
    Database::open(connection, Some(&password)).await.unwrap().connect().await.unwrap()
}

struct Fixture {
    request: Request,
    source: Conn,
    destination: Conn,
    events: Mutex<Vec<Event>>,
}

impl Fixture {
    async fn new(name: &str) -> Self {
        let source = connection("COPYDB_TEST_SOURCE_PORT", &format!("{name}_prod"));
        let mut destination = connection("COPYDB_TEST_DESTINATION_PORT", &format!("{name}_dev"));
        destination.writable = true;
        for connection in [&source, &destination] {
            let mut admin = open(&Connection { database: "mysql".into(), ..connection.clone() }).await;
            let database = &connection.database;
            admin.query_drop(format!("DROP DATABASE IF EXISTS {database}")).await.unwrap();
            admin.query_drop(format!("CREATE DATABASE {database}")).await.unwrap();
        }
        let password = Some(variable("COPYDB_TEST_PASSWORD"));
        let (from, to) = (open(&source).await, open(&destination).await);
        let job = Job {
            id: Uuid::new_v4(),
            name: name.into(),
            source: source.id,
            source_database: None,
            destination: Destination::Connection(destination.id),
            destination_database: None,
            tables: BTreeMap::new(),
            include_new_tables: true,
            schedule: Schedule::Manual,
            scheduled_since: Local::now(),
        };
        let request = Request {
            job,
            source: Endpoint { connection: source, password: password.clone() },
            destination: Target::Database(Endpoint { connection: destination, password }),
        };
        Self { request, source: from, destination: to, events: Mutex::default() }
    }

    fn target(&mut self) -> &mut Connection {
        match &mut self.request.destination {
            Target::Database(endpoint) => &mut endpoint.connection,
            Target::Folder(_) => panic!("not a database"),
        }
    }

    async fn run(&self) -> Summary {
        self.run_until(|_| false).await
    }

    async fn run_until(&self, cancel_when: impl Fn(&Event) -> bool + Send + Sync) -> Summary {
        let cancel = CancellationToken::new();
        copy::run(&self.request, &cancel, &|event| {
            if cancel_when(&event) {
                cancel.cancel();
            }
            self.events.lock().unwrap().push(event);
        })
        .await
    }

    fn warnings(&self) -> Vec<String> {
        let events = self.events.lock().unwrap();
        events.iter().filter_map(|e| if let Event::Warning(w) = e { Some(w.clone()) } else { None }).collect()
    }

    async fn destination_tables(&mut self) -> Vec<String> {
        self.destination.query("SHOW TABLES").await.unwrap()
    }
}

async fn execute(conn: &mut Conn, statements: &[&str]) {
    for statement in statements {
        conn.query_drop(*statement).await.unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
}

async fn create_every_type(conn: &mut Conn) {
    execute(
        conn,
        &[
            "SET SESSION sql_mode = 'NO_AUTO_VALUE_ON_ZERO,ALLOW_INVALID_DATES'",
            "CREATE TABLE types (
                id bigint unsigned NOT NULL AUTO_INCREMENT PRIMARY KEY,
                tiny tinyint, small smallint unsigned, zero int(8) unsigned zerofill,
                exact decimal(40,12), single float, wide double, bits bit(17), flag tinyint(1),
                day date, moment datetime(6), stamp timestamp(3) NULL, clock time(6), calendar year,
                label varchar(200) COLLATE utf8mb4_bin, old varchar(50) CHARACTER SET latin1,
                fixed char(10), raw binary(6), var varbinary(300), body longtext, data longblob,
                kind enum('a','b','it''s'), tags set('x','y','z'), doc json, place point,
                double_tiny int GENERATED ALWAYS AS (tiny * 2) STORED,
                virtual_tiny int GENERATED ALWAYS AS (tiny + 1) VIRTUAL,
                hidden int DEFAULT 7 INVISIBLE,
                KEY label_key (label), FULLTEXT KEY body_key (body)
             ) COMMENT='it''s, a \"comment\"'",
            "INSERT INTO types (id) VALUES (0)",
            "INSERT INTO types (id, tiny, small, zero, exact, single, wide, bits, flag, day, moment, stamp, clock,
                calendar, label, old, fixed, raw, var, body, data, kind, tags, doc, place, hidden) VALUES
             (18446744073709551615, -128, 65535, 42, -1234567890123456789012345678.123456789012, 16777.217,
              2.2250738585072014e-308, b'10101010101010101', 1, '2024-02-31', '9999-12-31 23:59:59.999999',
              '2026-10-25 01:30:00.125', '-838:59:59.000000', 1901, 'été 🎉 \\'\\\\\\n\\0', 'café', 'pad',
              x'00ff27005c0a', x'00015c27ff1a', REPEAT('long ''text'' ', 5000), RANDOM_BYTES(1000), 'it''s', 'x,z',
              '{\"k\": [1, 2.5, \"é🎉\", null]}', ST_GeomFromText('POINT(1.5 -2)'), 99),
             (5, 0, 0, 0, 0, 3.4028234e38, -1.7976931348623157e308, b'0', 0, '0000-00-00', '0000-00-00 00:00:00',
              NULL, '00:00:00.000001', 0, '', '', '', '', '', '', '', 'a', '', '[]', NULL, NULL)",
            "CREATE TABLE `odd ``name` (`select` int, `a``b` text)",
            "INSERT INTO `odd ``name` VALUES (1, 'x'), (NULL, NULL)",
            "CREATE TABLE empty_one (id int)",
            "CREATE TABLE many (id int PRIMARY KEY AUTO_INCREMENT, noise varchar(100), amount double)",
            "SET SESSION cte_max_recursion_depth = 200000",
            "INSERT INTO many (noise, amount) WITH RECURSIVE n AS (SELECT 1 i UNION ALL SELECT i+1 FROM n WHERE i < 120000)
             SELECT SHA2(i, 256), RAND(i) FROM n",
        ],
    )
    .await;
}

async fn checksum(conn: &mut Conn, table: &str) -> Option<u64> {
    let row: Option<(String, Option<u64>)> =
        conn.query_first(format!("CHECKSUM TABLE `{table}`")).await.unwrap();
    row.unwrap().1
}

async fn definition(conn: &mut Conn, table: &str) -> String {
    let row: Option<(String, String)> =
        conn.query_first(format!("SHOW CREATE TABLE `{table}`")).await.unwrap();
    row.unwrap().1
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-servers.sh"]
async fn copies_every_type_exactly() {
    let mut fixture = Fixture::new("types").await;
    create_every_type(&mut fixture.source).await;

    let summary = fixture.run().await;
    assert_eq!(summary.outcome, Outcome::Succeeded);
    assert_eq!((summary.tables, summary.rows), (4, 120_005));
    assert_eq!(fixture.warnings(), Vec::<String>::new());
    for table in ["types", "odd ``name", "empty_one", "many"] {
        assert_eq!(
            checksum(&mut fixture.source, table).await,
            checksum(&mut fixture.destination, table).await,
            "{table}"
        );
        assert_eq!(
            definition(&mut fixture.source, table).await,
            definition(&mut fixture.destination, table).await
        );
    }
    assert_eq!(fixture.destination_tables().await.len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-servers.sh"]
async fn replaces_related_tables_and_keeps_the_others() {
    let mut fixture = Fixture::new("relations").await;
    let schema = [
        "CREATE TABLE users (id int PRIMARY KEY, name varchar(20), CONSTRAINT named CHECK (id > 0), CHECK (id < 1000))",
        "CREATE TABLE orders (id int PRIMARY KEY, user_id int, total int DEFAULT 0,
            CONSTRAINT fk_user FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE)",
    ];
    execute(&mut fixture.source, &schema).await;
    execute(&mut fixture.destination, &schema).await;
    execute(
        &mut fixture.source,
        &[
            "CREATE TRIGGER doubled BEFORE INSERT ON orders FOR EACH ROW SET NEW.total = NEW.total * 2",
            "INSERT INTO users VALUES (1, 'prod'), (2, 'prod')",
            "INSERT INTO orders VALUES (10, 1, 5), (11, 2, 6)",
            "CREATE TABLE logs (id int)",
            "INSERT INTO logs VALUES (1)",
            "CREATE TABLE secrets (id int)",
        ],
    )
    .await;
    execute(
        &mut fixture.destination,
        &[
            "INSERT INTO users VALUES (1, 'dev')",
            "CREATE TABLE dev_only (id int PRIMARY KEY, user_id int,
                CONSTRAINT dev_fk FOREIGN KEY (user_id) REFERENCES users (id))",
            "INSERT INTO dev_only VALUES (1, 1)",
        ],
    )
    .await;
    fixture.request.job.tables =
        BTreeMap::from([("logs".into(), TableMode::StructureOnly), ("secrets".into(), TableMode::Skip)]);

    // Twice, because the second run replaces tables made by the first.
    for _ in 0..2 {
        assert_eq!(fixture.run().await.outcome, Outcome::Succeeded);
    }
    assert_eq!(fixture.warnings(), Vec::<String>::new());
    assert_eq!(fixture.destination_tables().await, ["dev_only", "logs", "orders", "users"]);
    for table in ["users", "orders"] {
        assert_eq!(
            definition(&mut fixture.source, table).await,
            definition(&mut fixture.destination, table).await
        );
        assert_eq!(
            checksum(&mut fixture.source, table).await,
            checksum(&mut fixture.destination, table).await
        );
    }
    let logs: Option<i64> = fixture.destination.query_first("SELECT COUNT(*) FROM logs").await.unwrap();
    assert_eq!(logs, Some(0));

    // Foreign keys work again, including one from a table that was not copied.
    let conn = &mut fixture.destination;
    assert!(conn.query_drop("INSERT INTO dev_only VALUES (2, 999)").await.is_err());
    assert!(conn.query_drop("INSERT INTO orders VALUES (12, 999, 1)").await.is_err());
    execute(conn, &["INSERT INTO orders VALUES (12, 1, 21)"]).await;
    let total: Option<i64> = conn.query_first("SELECT total FROM orders WHERE id = 12").await.unwrap();
    assert_eq!(total, Some(42), "the trigger was copied");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-servers.sh"]
async fn a_failed_or_cancelled_run_changes_nothing() {
    let mut fixture = Fixture::new("failures").await;
    execute(
        &mut fixture.source,
        &[
            "CREATE TABLE a (id int)",
            "INSERT INTO a VALUES (1), (2)",
            "CREATE TABLE z (body longtext)",
            // Larger than the destination accepts in one packet.
            "INSERT INTO z VALUES (REPEAT('x', 3000000))",
        ],
    )
    .await;
    execute(&mut fixture.destination, &["CREATE TABLE a (id int, dev int)", "INSERT INTO a VALUES (7, 7)"]).await;

    let summary = fixture.run().await;
    let Outcome::Failed(reason) = summary.outcome else { panic!("{summary:?}") };
    assert!(reason.contains("table z"), "{reason}");
    println!("reported: {reason}");

    let summary = fixture.run_until(|event| matches!(event, Event::TableLoaded { index: 0, .. })).await;
    assert_eq!(summary.outcome, Outcome::Cancelled);

    assert_eq!(fixture.destination_tables().await, ["a"]);
    let rows: Vec<(i32, i32)> = fixture.destination.query("SELECT * FROM a").await.unwrap();
    assert_eq!(rows, [(7, 7)]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-servers.sh"]
async fn refuses_unsafe_requests() {
    let mut fixture = Fixture::new("unsafe").await;
    execute(&mut fixture.source, &["CREATE TABLE a (id int)"]).await;

    let mut read_only = Database::open(
        &fixture.request.source.connection,
        fixture.request.source.password.as_deref(),
    )
    .await
    .unwrap()
    .connect_read_only()
    .await
    .unwrap();
    assert!(read_only.query_drop("INSERT INTO a VALUES (1)").await.is_err());
    assert!(read_only.query_drop("DROP TABLE a").await.is_err());

    fixture.target().writable = false;
    let Outcome::Failed(reason) = fixture.run().await.outcome else { panic!() };
    assert!(reason.contains("does not allow"), "{reason}");

    // The same database under another connection.
    let mut twin = fixture.request.source.connection.clone();
    twin.id = Uuid::new_v4();
    twin.host = "localhost".into();
    twin.writable = true;
    *fixture.target() = twin;
    let Outcome::Failed(reason) = fixture.run().await.outcome else { panic!() };
    assert!(reason.contains("same database"), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-servers.sh"]
async fn copies_between_databases_of_one_connection() {
    let mut fixture = Fixture::new("listed").await;
    execute(
        &mut fixture.source,
        &[
            "DROP DATABASE IF EXISTS listed_copy",
            "CREATE DATABASE listed_copy",
            "CREATE TABLE a (id int)",
            "INSERT INTO a VALUES (1), (2)",
        ],
    )
    .await;
    let password = fixture.request.source.password.clone();
    let server = Connection {
        database: String::new(),
        writable: true,
        ..fixture.request.source.connection.clone()
    };
    let Found::Databases(names) = db::check(&server, password.as_deref()).await.unwrap().found else { panic!() };
    assert!(names.contains(&"listed_prod".into()) && names.contains(&"listed_copy".into()), "{names:?}");
    assert!(!names.contains(&"mysql".into()) && !names.contains(&"information_schema".into()), "{names:?}");
    assert!(Database::open(&server, password.as_deref()).await.is_err());

    fixture.request.source.connection = server.with_database(Some("listed_prod")).unwrap();
    *fixture.target() = server.with_database(Some("listed_prod")).unwrap();
    let Outcome::Failed(reason) = fixture.run().await.outcome else { panic!() };
    assert!(reason.contains("same database"), "{reason}");

    *fixture.target() = server.with_database(Some("listed_copy")).unwrap();
    assert_eq!(fixture.run().await.outcome, Outcome::Succeeded);
    let mut copy = open(&server.with_database(Some("listed_copy")).unwrap()).await;
    assert_eq!(checksum(&mut fixture.source, "a").await, checksum(&mut copy, "a").await);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-servers.sh"]
async fn copies_through_ssh_tunnels() {
    let mut fixture = Fixture::new("tunnels").await;
    execute(&mut fixture.source, &["CREATE TABLE a (id int)", "INSERT INTO a VALUES (1), (2)"]).await;
    let ssh = SshTunnel { host: variable("COPYDB_TEST_SSH_HOST"), ..Default::default() };
    fixture.request.source.connection.ssh = Some(ssh.clone());
    fixture.target().ssh = Some(ssh);

    let source = &fixture.request.source;
    let tunnelled = Database::open(&source.connection, source.password.as_deref()).await.unwrap();
    let mut conn = tunnelled.connect().await.unwrap();
    let transport: Option<String> = conn
        .query_first(
            "SELECT connection_type FROM performance_schema.threads WHERE processlist_id = CONNECTION_ID()",
        )
        .await
        .unwrap();
    assert_eq!(transport.as_deref(), Some("TCP/IP"), "must not switch to a local socket");

    assert_eq!(fixture.run().await.outcome, Outcome::Succeeded);
    assert_eq!(checksum(&mut fixture.source, "a").await, checksum(&mut fixture.destination, "a").await);

    fixture.request.source.connection.ssh = Some(SshTunnel { host: "nowhere.invalid".into(), ..Default::default() });
    let Outcome::Failed(reason) = fixture.run().await.outcome else { panic!() };
    assert!(reason.contains("SSH tunnel to nowhere.invalid failed"), "{reason}");
    println!("reported: {reason}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-servers.sh"]
async fn a_backup_restores_exactly() {
    let mut fixture = Fixture::new("backup").await;
    create_every_type(&mut fixture.source).await;
    execute(
        &mut fixture.source,
        &[
            "CREATE TABLE a_child (id int PRIMARY KEY, parent int,
                CONSTRAINT child_fk FOREIGN KEY (parent) REFERENCES many (id), CONSTRAINT named CHECK (id > 0))",
            "INSERT INTO a_child VALUES (1, 5)",
            "CREATE TRIGGER bump BEFORE INSERT ON a_child FOR EACH ROW BEGIN SET NEW.id = NEW.id + 100; SET @x = 1; END",
            "CREATE TABLE logs (id int)",
            "INSERT INTO logs VALUES (1)",
        ],
    )
    .await;
    // Restoring replaces what is there.
    execute(&mut fixture.destination, &["CREATE TABLE a_child (old int)"]).await;
    fixture.request.job.tables = BTreeMap::from([("logs".into(), TableMode::StructureOnly)]);

    let folder = std::env::temp_dir().join(format!("copydb-test-{}", Uuid::new_v4()));
    let backups = BackupFolder { path: folder.clone(), keep: Some(1) };
    fixture.request.destination = Target::Folder(backups);

    let Outcome::Failed(reason) = fixture.run().await.outcome else { panic!() };
    assert!(reason.contains("does not exist"), "{reason}");
    std::fs::create_dir(&folder).unwrap();

    let summary = fixture.run_until(|event| matches!(event, Event::Rows(_))).await;
    assert_eq!(summary.outcome, Outcome::Cancelled);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0, "a cancelled backup leaves no file");

    let summary = fixture.run().await;
    assert_eq!(summary.outcome, Outcome::Succeeded);
    assert_eq!((summary.tables, summary.rows), (6, 120_006));
    assert_eq!(fixture.warnings(), Vec::<String>::new());
    let file = summary.file.unwrap();
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);

    let restored = std::process::Command::new("sh")
        .args(["-c", r#"unzip -p "$1" | mysql --no-defaults -h 127.0.0.1 -P "$2" -u copydb backup_dev"#, "sh"])
        .arg(&file)
        .arg(variable("COPYDB_TEST_DESTINATION_PORT"))
        .env("MYSQL_PWD", variable("COPYDB_TEST_PASSWORD"))
        .output()
        .unwrap();
    assert!(restored.status.success(), "{}", String::from_utf8_lossy(&restored.stderr));
    std::fs::remove_dir_all(&folder).unwrap();

    for table in ["types", "odd ``name", "empty_one", "many", "a_child", "logs"] {
        assert_eq!(
            definition(&mut fixture.source, table).await,
            definition(&mut fixture.destination, table).await
        );
        if table != "logs" {
            let expected = checksum(&mut fixture.source, table).await;
            assert_eq!(expected, checksum(&mut fixture.destination, table).await, "{table}");
        }
    }
    let conn = &mut fixture.destination;
    let logs: Option<i64> = conn.query_first("SELECT COUNT(*) FROM logs").await.unwrap();
    assert_eq!(logs, Some(0));
    execute(conn, &["INSERT INTO a_child VALUES (2, 5)"]).await;
    let bumped: Option<i64> = conn.query_first("SELECT MAX(id) FROM a_child").await.unwrap();
    assert_eq!(bumped, Some(102), "the trigger was restored");
}

pub mod schema;

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;

use crate::security::SECRET_PLACEHOLDER;

const SCHEMA_MIGRATION_ID: &str = "opsbatch_schema";
const CURRENT_SCHEMA_VERSION: i64 = 6;

/// 内置默认仓库：首次启动（github_repos 为空）时自动注入，无需用户手动添加。
pub const DEFAULT_LIBRARY_REPO_URL: &str = "https://github.com/Mio888888/OpsBatch-Library";
pub const DEFAULT_LIBRARY_REPO_BRANCH: &str = "main";
const DEFAULT_LIBRARY_REPO_ID: &str = "opsbatch-default-library-repo";

/// 共享 SQLite 连接池类型别名。
pub type DbPool = Pool<SqliteConnectionManager>;

pub struct Database {
    pub pool: DbPool,
}

#[cfg(test)]
mod tests {
    use super::{
        Database, CURRENT_SCHEMA_VERSION, DEFAULT_LIBRARY_REPO_BRANCH, DEFAULT_LIBRARY_REPO_ID,
        DEFAULT_LIBRARY_REPO_URL,
    };

    fn temp_db_path(name: &str) -> std::path::PathBuf {
        let unique = format!(
            "opsbatch-{}-{}.db",
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    #[test]
    fn init_tables_migrates_scheduled_pull_strategy_to_startup_update() {
        let db_path = temp_db_path("startup-update-migration");
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open fixture db");
            conn.execute_batch(
                "
                CREATE TABLE github_repos (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    branch TEXT DEFAULT 'main',
                    token TEXT,
                    pull_strategy TEXT DEFAULT 'manual',
                    last_pulled_at TEXT,
                    enabled INTEGER DEFAULT 1
                );
                INSERT INTO github_repos (id, url, pull_strategy) VALUES
                    ('manual-repo', 'https://example.com/manual.git', 'manual'),
                    ('daily-repo', 'https://example.com/daily.git', 'daily'),
                    ('weekly-repo', 'https://example.com/weekly.git', 'weekly');
                ",
            )
            .expect("seed fixture db");
        }

        let database = Database::new(&db_path).expect("open db");
        database.init_tables().expect("init tables");

        let conn = database.pool.get().expect("get db conn");
        let manual: i32 = conn
            .query_row(
                "SELECT update_on_startup FROM github_repos WHERE id='manual-repo'",
                [],
                |row| row.get(0),
            )
            .expect("manual repo");
        let daily: i32 = conn
            .query_row(
                "SELECT update_on_startup FROM github_repos WHERE id='daily-repo'",
                [],
                |row| row.get(0),
            )
            .expect("daily repo");
        let weekly: i32 = conn
            .query_row(
                "SELECT update_on_startup FROM github_repos WHERE id='weekly-repo'",
                [],
                |row| row.get(0),
            )
            .expect("weekly repo");

        assert_eq!(0, manual);
        assert_eq!(1, daily);
        assert_eq!(1, weekly);

        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_records_current_schema_version() {
        let db_path = temp_db_path("schema-version");
        let database = Database::new(&db_path).expect("open db");

        database.init_tables().expect("init tables");

        let conn = database.pool.get().expect("get db conn");
        let version: i64 = conn
            .query_row(
                "SELECT version FROM schema_migrations WHERE id='opsbatch_schema'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");

        assert_eq!(CURRENT_SCHEMA_VERSION, version);

        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_skips_legacy_migrations_after_current_version_is_recorded() {
        let db_path = temp_db_path("schema-version-fast-path");
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open fixture db");
            conn.execute_batch(
                "
                CREATE TABLE schema_migrations (
                    id TEXT PRIMARY KEY,
                    version INTEGER NOT NULL,
                    applied_at TEXT DEFAULT (datetime('now', 'localtime'))
                );
                CREATE TABLE github_repos (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    branch TEXT DEFAULT 'main',
                    token TEXT,
                    pull_strategy TEXT DEFAULT 'manual',
                    last_pulled_at TEXT,
                    enabled INTEGER DEFAULT 1
                );
                INSERT INTO github_repos (id, url, pull_strategy) VALUES
                    ('daily-repo', 'https://example.com/daily.git', 'daily');
                ",
            )
            .expect("seed fixture db");
            conn.execute(
                "INSERT INTO schema_migrations (id, version) VALUES ('opsbatch_schema', ?1)",
                rusqlite::params![CURRENT_SCHEMA_VERSION],
            )
            .expect("seed current schema version");
        }

        let database = Database::new(&db_path).expect("open db");
        database.init_tables().expect("init tables");

        let conn = database.pool.get().expect("get db conn");
        let version: i64 = conn
            .query_row(
                "SELECT version FROM schema_migrations WHERE id='opsbatch_schema'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");
        assert_eq!(CURRENT_SCHEMA_VERSION, version);

        let has_update_on_startup: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('github_repos') WHERE name='update_on_startup'",
                [],
                |row| row.get(0),
            )
            .expect("column check");
        assert_eq!(0, has_update_on_startup);

        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_fast_path_stays_lightweight_after_schema_is_current() {
        let db_path = temp_db_path("schema-version-timing");
        let database = Database::new(&db_path).expect("open db");

        database.init_tables().expect("first init");

        let started_at = std::time::Instant::now();
        database.init_tables().expect("second init");
        let elapsed = started_at.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "current schema init should only check migration version, elapsed: {:?}",
            elapsed
        );

        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_seeds_default_library_repo_on_empty_database() {
        let db_path = temp_db_path("default-repo-seed");
        let database = Database::new(&db_path).expect("open db");

        database.init_tables().expect("init tables");

        let conn = database.pool.get().expect("get db conn");
        let (url, branch, enabled, update_on_startup): (String, String, i32, i32) = conn
            .query_row(
                "SELECT url, branch, enabled, update_on_startup FROM github_repos WHERE id=?1",
                rusqlite::params![DEFAULT_LIBRARY_REPO_ID],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("default library repo");

        assert_eq!(url, DEFAULT_LIBRARY_REPO_URL);
        assert_eq!(branch, DEFAULT_LIBRARY_REPO_BRANCH);
        assert_eq!(enabled, 1, "default repo should be enabled");
        assert_eq!(
            update_on_startup, 1,
            "default repo should update on startup"
        );

        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_does_not_seed_default_repo_when_user_has_repos() {
        let db_path = temp_db_path("default-repo-skip");
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open fixture db");
            conn.execute_batch(
                "
                CREATE TABLE github_repos (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    branch TEXT DEFAULT 'main',
                    token TEXT,
                    last_pulled_at TEXT,
                    update_on_startup INTEGER DEFAULT 0,
                    enabled INTEGER DEFAULT 1
                );
                INSERT INTO github_repos (id, url) VALUES ('user-repo', 'https://example.com/lib.git');
                ",
            )
            .expect("seed fixture db");
        }

        let database = Database::new(&db_path).expect("open db");
        database.init_tables().expect("init tables");

        let conn = database.pool.get().expect("get db conn");
        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM github_repos WHERE id=?1",
                rusqlite::params![DEFAULT_LIBRARY_REPO_ID],
                |row| row.get(0),
            )
            .unwrap_or(0);
        assert_eq!(
            0, count,
            "default repo must not be injected when the user already has repos"
        );

        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_re_seed_default_repo_idempotent() {
        let db_path = temp_db_path("default-repo-idempotent");
        let database = Database::new(&db_path).expect("open db");

        database.init_tables().expect("first init");
        database.init_tables().expect("second init");

        let conn = database.pool.get().expect("get db conn");
        let count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM github_repos WHERE id=?1",
                rusqlite::params![DEFAULT_LIBRARY_REPO_ID],
                |row| row.get(0),
            )
            .unwrap_or(0);
        assert_eq!(1, count, "default repo should not be duplicated on re-init");

        drop(conn);
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_upgrades_v1_database_to_v2_and_creates_cloud_tables() {
        let db_path = temp_db_path("upgrade-v1-to-v2");
        {
            // 构造已有 v1 数据库：已记录 schema_migrations version=1，但尚未存在 cloud_* 表
            let conn = rusqlite::Connection::open(&db_path).expect("open fixture db");
            conn.execute_batch(
                "
                CREATE TABLE schema_migrations (
                    id TEXT PRIMARY KEY,
                    version INTEGER NOT NULL,
                    applied_at TEXT DEFAULT (datetime('now', 'localtime'))
                );
                INSERT INTO schema_migrations (id, version) VALUES ('opsbatch_schema', 1);

                CREATE TABLE hosts (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    ip TEXT NOT NULL,
                    port INTEGER DEFAULT 22,
                    auth_type TEXT DEFAULT 'password',
                    username TEXT DEFAULT 'root',
                    password TEXT,
                    private_key TEXT,
                    os TEXT DEFAULT 'linux',
                    tags TEXT DEFAULT '[]',
                    group_id TEXT,
                    remark TEXT DEFAULT '',
                    status TEXT DEFAULT 'unknown',
                    jump_chain TEXT DEFAULT '[]',
                    rdp_settings TEXT DEFAULT '{}',
                    proxy_settings TEXT DEFAULT '{}',
                    created_at TEXT DEFAULT (datetime('now', 'localtime')),
                    updated_at TEXT DEFAULT (datetime('now', 'localtime'))
                );
                INSERT INTO hosts (id, name, ip) VALUES ('host-existing', 'existing-vm', '10.0.0.1');

                CREATE TABLE github_repos (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    branch TEXT DEFAULT 'main',
                    token TEXT,
                    last_pulled_at TEXT,
                    update_on_startup INTEGER DEFAULT 0,
                    enabled INTEGER DEFAULT 1
                );
                INSERT INTO github_repos (id, url) VALUES ('user-repo', 'https://example.com/lib.git');
                ",
            )
            .expect("seed v1 fixture db");
        }

        let database = Database::new(&db_path).expect("open db");
        database.init_tables().expect("upgrade v1 to v2");

        let conn = database.pool.get().expect("get db conn");

        // 验证 schema 版本已升至当前版本（兼容 v3 及后续版本）
        let version: i64 = conn
            .query_row(
                "SELECT version FROM schema_migrations WHERE id='opsbatch_schema'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");
        assert!(version >= 2, "schema 版本应至少升级到 v2");
        assert_eq!(CURRENT_SCHEMA_VERSION, version);

        // 验证 4 张 cloud_* 表与 3 个索引已成功创建
        for table in [
            "cloud_accounts",
            "cloud_instances",
            "cloud_host_links",
            "cloud_operations",
        ] {
            let exists: i32 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    rusqlite::params![table],
                    |row| row.get(0),
                )
                .expect("check table exists");
            assert_eq!(1, exists, "表 {table} 应在升级后存在");
        }

        for index in [
            "idx_cloud_instances_account",
            "idx_cloud_links_instance",
            "idx_cloud_ops_created",
        ] {
            let exists: i32 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    rusqlite::params![index],
                    |row| row.get(0),
                )
                .expect("check index exists");
            assert_eq!(1, exists, "索引 {index} 应在升级后存在");
        }

        // 验证原有主机数据在升级后完好保留
        let existing_ip: String = conn
            .query_row("SELECT ip FROM hosts WHERE id='host-existing'", [], |row| {
                row.get(0)
            })
            .expect("existing host preserved");
        assert_eq!("10.0.0.1", existing_ip);

        // 验证表默认值写入与外键级联删除（ON DELETE CASCADE）
        conn.execute(
            "INSERT INTO cloud_accounts (id, provider, name) VALUES ('acc-1', 'aliyun', '测试账号')",
            [],
        )
        .expect("insert cloud account");

        let (read_only, enabled, auto_sync_minutes, extra, regions): (i32, i32, i32, String, String) =
            conn.query_row(
                "SELECT read_only, enabled, auto_sync_minutes, extra, regions FROM cloud_accounts WHERE id='acc-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .expect("query account defaults");
        assert_eq!(
            (0, 1, 0, "{}".to_string(), "[]".to_string()),
            (read_only, enabled, auto_sync_minutes, extra, regions)
        );

        conn.execute_batch(
            "
            INSERT INTO hosts (id, name, ip) VALUES ('host-cascade', 'cascade-vm', '10.0.0.2');
            INSERT INTO cloud_instances (account_id, region, instance_id, name, public_ip)
            VALUES
                ('acc-1', 'cn-hangzhou', 'i-001', 'vm-1', '1.1.1.1'),
                ('acc-1', 'cn-hangzhou', 'i-002', 'vm-2', '1.1.1.2');
            INSERT INTO cloud_host_links (host_id, account_id, region, instance_id)
            VALUES
                ('host-existing', 'acc-1', 'cn-hangzhou', 'i-001'),
                ('host-cascade', 'acc-1', 'cn-hangzhou', 'i-002');
            INSERT INTO cloud_operations (id, account_id, region, resource_id, action, status)
            VALUES ('op-1', 'acc-1', 'cn-hangzhou', 'i-001', 'start', 'success');
            ",
        )
        .expect("seed cloud rows");

        // 删除主机应级联删除对应的 cloud_host_links 记录
        conn.execute("DELETE FROM hosts WHERE id='host-cascade'", [])
            .expect("delete host");
        let links_after_host_delete: i32 = conn
            .query_row("SELECT COUNT(*) FROM cloud_host_links", [], |row| {
                row.get(0)
            })
            .expect("count links after host delete");
        assert_eq!(1, links_after_host_delete);

        // 删除云账号应级联删除其 cloud_instances 与剩余 cloud_host_links，但不影响 cloud_operations 审计记录
        conn.execute("DELETE FROM cloud_accounts WHERE id='acc-1'", [])
            .expect("delete cloud account");
        let instances_after_acc_delete: i32 = conn
            .query_row("SELECT COUNT(*) FROM cloud_instances", [], |row| row.get(0))
            .expect("count instances after account delete");
        let links_after_acc_delete: i32 = conn
            .query_row("SELECT COUNT(*) FROM cloud_host_links", [], |row| {
                row.get(0)
            })
            .expect("count links after account delete");
        let ops_after_acc_delete: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM cloud_operations WHERE id='op-1'",
                [],
                |row| row.get(0),
            )
            .expect("count ops after account delete");
        assert_eq!(0, instances_after_acc_delete);
        assert_eq!(0, links_after_acc_delete);
        assert_eq!(1, ops_after_acc_delete);

        drop(conn);
        // 再次调用 init_tables 应保持幂等
        database.init_tables().expect("re-init after upgrade");
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_upgrades_v2_database_to_v3_and_creates_cloud_temp_rules() {
        let db_path = temp_db_path("upgrade-v2-to-v3");
        {
            // 构造已有 v2 数据库：已记录 schema_migrations version=2 且存在 v2 阶段 cloud_* 表，但尚未创建 cloud_temp_rules
            let conn = rusqlite::Connection::open(&db_path).expect("open fixture db");
            conn.execute_batch(
                "
                CREATE TABLE schema_migrations (
                    id TEXT PRIMARY KEY,
                    version INTEGER NOT NULL,
                    applied_at TEXT DEFAULT (datetime('now', 'localtime'))
                );
                INSERT INTO schema_migrations (id, version) VALUES ('opsbatch_schema', 2);

                CREATE TABLE hosts (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    ip TEXT NOT NULL,
                    port INTEGER DEFAULT 22,
                    auth_type TEXT DEFAULT 'password',
                    username TEXT DEFAULT 'root',
                    password TEXT,
                    private_key TEXT,
                    os TEXT DEFAULT 'linux',
                    tags TEXT DEFAULT '[]',
                    group_id TEXT,
                    remark TEXT DEFAULT '',
                    status TEXT DEFAULT 'unknown',
                    jump_chain TEXT DEFAULT '[]',
                    rdp_settings TEXT DEFAULT '{}',
                    proxy_settings TEXT DEFAULT '{}',
                    created_at TEXT DEFAULT (datetime('now', 'localtime')),
                    updated_at TEXT DEFAULT (datetime('now', 'localtime'))
                );

                CREATE TABLE github_repos (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    branch TEXT DEFAULT 'main',
                    token TEXT,
                    last_pulled_at TEXT,
                    update_on_startup INTEGER DEFAULT 0,
                    enabled INTEGER DEFAULT 1
                );
                INSERT INTO github_repos (id, url) VALUES ('user-repo', 'https://example.com/lib.git');

                CREATE TABLE cloud_accounts (
                    id TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    name TEXT NOT NULL,
                    access_key_id TEXT NOT NULL DEFAULT '',
                    extra TEXT DEFAULT '{}',
                    regions TEXT DEFAULT '[]',
                    env TEXT DEFAULT '',
                    read_only INTEGER DEFAULT 0,
                    enabled INTEGER DEFAULT 1,
                    auto_sync_minutes INTEGER DEFAULT 0,
                    last_sync_at TEXT,
                    last_sync_error TEXT,
                    created_at TEXT DEFAULT (datetime('now','localtime')),
                    updated_at TEXT DEFAULT (datetime('now','localtime'))
                );
                INSERT INTO cloud_accounts (id, provider, name) VALUES
                    ('acc-v2', 'aliyun', 'v2-已有账号'),
                    ('acc-keep', 'tencent', 'v2-保留账号');

                CREATE TABLE cloud_instances (
                    account_id TEXT NOT NULL REFERENCES cloud_accounts(id) ON DELETE CASCADE,
                    region TEXT NOT NULL,
                    instance_id TEXT NOT NULL,
                    kind TEXT NOT NULL DEFAULT 'vm',
                    name TEXT DEFAULT '',
                    public_ip TEXT DEFAULT '',
                    private_ip TEXT DEFAULT '',
                    os TEXT DEFAULT '',
                    status TEXT DEFAULT '',
                    instance_type TEXT DEFAULT '',
                    zone TEXT DEFAULT '',
                    charge_type TEXT DEFAULT '',
                    expire_at TEXT DEFAULT '',
                    tags TEXT DEFAULT '{}',
                    gone INTEGER DEFAULT 0,
                    synced_at TEXT DEFAULT '',
                    PRIMARY KEY (account_id, region, instance_id)
                );

                CREATE TABLE cloud_host_links (
                    host_id TEXT PRIMARY KEY REFERENCES hosts(id) ON DELETE CASCADE,
                    account_id TEXT NOT NULL REFERENCES cloud_accounts(id) ON DELETE CASCADE,
                    region TEXT NOT NULL,
                    instance_id TEXT NOT NULL,
                    follow_ip INTEGER DEFAULT 1
                );

                CREATE TABLE cloud_operations (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL DEFAULT '',
                    region TEXT NOT NULL DEFAULT '',
                    resource_id TEXT NOT NULL DEFAULT '',
                    action TEXT NOT NULL,
                    params TEXT DEFAULT '{}',
                    status TEXT NOT NULL,
                    request_id TEXT DEFAULT '',
                    error TEXT DEFAULT '',
                    source TEXT NOT NULL DEFAULT 'ui',
                    created_at TEXT DEFAULT (datetime('now','localtime'))
                );

                CREATE INDEX idx_cloud_instances_account ON cloud_instances(account_id, gone);
                CREATE INDEX idx_cloud_links_instance ON cloud_host_links(account_id, region, instance_id);
                CREATE INDEX idx_cloud_ops_created ON cloud_operations(created_at DESC);
                ",
            )
            .expect("seed v2 fixture db");
        }

        let database = Database::new(&db_path).expect("open db");
        database.init_tables().expect("upgrade v2 to v3");

        let conn = database.pool.get().expect("get db conn");

        // 验证 schema 版本已升至当前最新版本
        let version: i64 = conn
            .query_row(
                "SELECT version FROM schema_migrations WHERE id='opsbatch_schema'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");
        assert_eq!(CURRENT_SCHEMA_VERSION, version);

        // 验证 cloud_temp_rules 表与 idx_cloud_temp_rules_active 索引已成功创建
        let table_exists: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='cloud_temp_rules'",
                [],
                |row| row.get(0),
            )
            .expect("check cloud_temp_rules table exists");
        assert_eq!(1, table_exists, "升级后应创建 cloud_temp_rules 表");

        let index_exists: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_cloud_temp_rules_active'",
                [],
                |row| row.get(0),
            )
            .expect("check idx_cloud_temp_rules_active index exists");
        assert_eq!(
            1, index_exists,
            "升级后应创建 idx_cloud_temp_rules_active 索引"
        );

        // 验证已有 v2 账号数据在升级后完好保留
        let acc_name: String = conn
            .query_row(
                "SELECT name FROM cloud_accounts WHERE id='acc-v2'",
                [],
                |row| row.get(0),
            )
            .expect("existing v2 account preserved");
        assert_eq!("v2-已有账号", acc_name);

        // 验证表默认值写入
        conn.execute(
            "INSERT INTO cloud_temp_rules (id, account_id, region, security_group_id, port_range, cidr, expires_at)
             VALUES ('rule-1', 'acc-v2', 'cn-hangzhou', 'sg-001', '22/22', '203.0.113.10/32', '2026-12-05 12:00:00')",
            [],
        )
        .expect("insert temp rule for acc-v2");

        let (instance_id, direction, protocol, description, revoked, revoked_at, created_at): (
            String,
            String,
            String,
            String,
            i32,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT instance_id, direction, protocol, description, revoked, revoked_at, created_at
                 FROM cloud_temp_rules WHERE id='rule-1'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .expect("query temp rule defaults");
        assert_eq!("", instance_id);
        assert_eq!("ingress", direction);
        assert_eq!("tcp", protocol);
        assert_eq!("", description);
        assert_eq!(0, revoked);
        assert!(revoked_at.is_none());
        assert!(created_at.as_deref().is_some_and(|s| !s.is_empty()));

        // 验证外键约束生效：引用不存在的 account_id 应被拒绝
        let fk_err = conn.execute(
            "INSERT INTO cloud_temp_rules (id, account_id, region, security_group_id, port_range, cidr, expires_at)
             VALUES ('rule-invalid', 'acc-missing', 'cn-hangzhou', 'sg-001', '22/22', '203.0.113.10/32', '2026-12-05 12:00:00')",
            [],
        );
        assert!(
            fk_err.is_err(),
            "引用不存在的 account_id 应触发外键约束错误"
        );

        // 再插入一条绑定另一账号的临时规则，验证 ON DELETE CASCADE 仅级联删除目标账号的规则
        conn.execute(
            "INSERT INTO cloud_temp_rules (id, account_id, region, security_group_id, port_range, cidr, expires_at)
             VALUES ('rule-keep', 'acc-keep', 'ap-guangzhou', 'sg-002', '3389/3389', '203.0.113.11/32', '2026-12-05 12:00:00')",
            [],
        )
        .expect("insert temp rule for acc-keep");

        conn.execute("DELETE FROM cloud_accounts WHERE id='acc-v2'", [])
            .expect("delete acc-v2");

        let v2_rule_count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM cloud_temp_rules WHERE account_id='acc-v2'",
                [],
                |row| row.get(0),
            )
            .expect("count v2 rules after account delete");
        let keep_rule_count: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM cloud_temp_rules WHERE id='rule-keep'",
                [],
                |row| row.get(0),
            )
            .expect("count keep rules after account delete");
        assert_eq!(
            0, v2_rule_count,
            "删除云账号应级联删除其 cloud_temp_rules 记录"
        );
        assert_eq!(
            1, keep_rule_count,
            "未删除账号的 cloud_temp_rules 记录应保留"
        );

        drop(conn);
        // 再次调用 init_tables 应保持幂等
        database
            .init_tables()
            .expect("re-init after v2->v3 upgrade");
        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn init_tables_upgrades_v3_database_to_v4_and_adds_cloud_columns() {
        let dir = std::env::temp_dir();
        let db_path = dir.join(format!("ops_core_db_v3_v4_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);

        {
            let conn = rusqlite::Connection::open(&db_path).expect("open v3 fixture db");
            conn.execute_batch(
                "
                PRAGMA foreign_keys = ON;
                CREATE TABLE schema_migrations (
                    id TEXT PRIMARY KEY,
                    version INTEGER NOT NULL,
                    applied_at TEXT DEFAULT (datetime('now', 'localtime'))
                );
                INSERT INTO schema_migrations (id, version) VALUES ('opsbatch_schema', 3);

                CREATE TABLE hosts (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    ip TEXT NOT NULL,
                    port INTEGER DEFAULT 22,
                    auth_type TEXT DEFAULT 'password',
                    username TEXT DEFAULT 'root',
                    password TEXT,
                    private_key TEXT,
                    os TEXT DEFAULT 'linux',
                    tags TEXT DEFAULT '[]',
                    group_id TEXT,
                    remark TEXT DEFAULT '',
                    status TEXT DEFAULT 'unknown',
                    jump_chain TEXT DEFAULT '[]',
                    rdp_settings TEXT DEFAULT '{}',
                    proxy_settings TEXT DEFAULT '{}',
                    created_at TEXT DEFAULT (datetime('now', 'localtime')),
                    updated_at TEXT DEFAULT (datetime('now', 'localtime'))
                );
                INSERT INTO hosts (id, name, ip, username)
                VALUES ('host-v3', 'v3-主机', '198.51.100.10', 'root');

                CREATE TABLE github_repos (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    branch TEXT DEFAULT 'main',
                    token TEXT,
                    last_pulled_at TEXT,
                    update_on_startup INTEGER DEFAULT 0,
                    enabled INTEGER DEFAULT 1
                );
                INSERT INTO github_repos (id, url) VALUES ('user-repo', 'https://example.com/lib.git');

                CREATE TABLE cloud_accounts (
                    id TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    name TEXT NOT NULL,
                    access_key_id TEXT NOT NULL DEFAULT '',
                    extra TEXT DEFAULT '{}',
                    regions TEXT DEFAULT '[]',
                    env TEXT DEFAULT '',
                    read_only INTEGER DEFAULT 0,
                    enabled INTEGER DEFAULT 1,
                    auto_sync_minutes INTEGER DEFAULT 0,
                    last_sync_at TEXT,
                    last_sync_error TEXT,
                    created_at TEXT DEFAULT (datetime('now','localtime')),
                    updated_at TEXT DEFAULT (datetime('now','localtime'))
                );
                INSERT INTO cloud_accounts (id, provider, name)
                VALUES ('acc-v3', 'gcp', 'v3-账号');

                CREATE TABLE cloud_host_links (
                    host_id TEXT PRIMARY KEY REFERENCES hosts(id) ON DELETE CASCADE,
                    account_id TEXT NOT NULL REFERENCES cloud_accounts(id) ON DELETE CASCADE,
                    region TEXT NOT NULL,
                    instance_id TEXT NOT NULL,
                    follow_ip INTEGER DEFAULT 1
                );
                INSERT INTO cloud_host_links (host_id, account_id, region, instance_id, follow_ip)
                VALUES ('host-v3', 'acc-v3', 'us-central1-a', 'inst-1', 1);

                CREATE TABLE cloud_temp_rules (
                    id TEXT PRIMARY KEY,
                    account_id TEXT NOT NULL REFERENCES cloud_accounts(id) ON DELETE CASCADE,
                    region TEXT NOT NULL,
                    security_group_id TEXT NOT NULL,
                    instance_id TEXT NOT NULL DEFAULT '',
                    direction TEXT NOT NULL DEFAULT 'ingress',
                    protocol TEXT NOT NULL DEFAULT 'tcp',
                    port_range TEXT NOT NULL,
                    cidr TEXT NOT NULL,
                    description TEXT DEFAULT '',
                    expires_at TEXT NOT NULL,
                    revoked INTEGER NOT NULL DEFAULT 0,
                    revoked_at TEXT,
                    created_at TEXT DEFAULT (datetime('now','localtime'))
                );
                INSERT INTO cloud_temp_rules (id, account_id, region, security_group_id, port_range, cidr, expires_at)
                VALUES ('rule-v3', 'acc-v3', 'us-central1', 'sg-v3', '22/22', '203.0.113.20/32', '2026-12-05T12:00:00Z');
                ",
            )
            .expect("seed v3 fixture db");
        }

        let database = Database::new(&db_path).expect("open db");
        database.init_tables().expect("upgrade v3 to v4");

        let conn = database.pool.get().expect("get db conn");
        let version: i64 = conn
            .query_row(
                "SELECT version FROM schema_migrations WHERE id='opsbatch_schema'",
                [],
                |row| row.get(0),
            )
            .expect("schema version");
        assert_eq!(CURRENT_SCHEMA_VERSION, version);

        let prefer_private_ip: i32 = conn
            .query_row(
                "SELECT prefer_private_ip FROM cloud_host_links WHERE host_id='host-v3'",
                [],
                |row| row.get(0),
            )
            .expect("prefer_private_ip migrated with default 0");
        assert_eq!(0, prefer_private_ip);

        let (remote_rule_id, revoke_attempts, next_retry_at, revoke_last_error): (
            String,
            i64,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT remote_rule_id, revoke_attempts, next_retry_at, revoke_last_error
                 FROM cloud_temp_rules WHERE id='rule-v3'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("cloud_temp_rules v4 columns migrated");
        assert_eq!("", remote_rule_id);
        assert_eq!(0, revoke_attempts);
        assert!(next_retry_at.is_none());
        assert_eq!("", revoke_last_error);

        drop(conn);
        database
            .init_tables()
            .expect("re-init after v3->v4 upgrade");
        let _ = std::fs::remove_file(db_path);
    }
}

fn migrate_json_secret_to_keychain<F>(
    id: &str,
    settings: Option<String>,
    field: &str,
    store: F,
) -> Result<Option<String>, String>
where
    F: FnOnce(&str, &str) -> Result<(), String>,
{
    let Some(raw) = settings else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("忽略损坏的 host settings JSON (id={id}): {e}");
            return Ok(None);
        }
    };
    let Some(object) = value.as_object_mut() else {
        return Ok(None);
    };
    let Some(mut secret) = object
        .get(field)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != SECRET_PLACEHOLDER)
        .map(str::to_string)
    else {
        return Ok(None);
    };

    let store_res = store(id, &secret);
    crate::security::zeroize_string(&mut secret);
    store_res?;
    object.insert(
        field.to_string(),
        serde_json::Value::String(SECRET_PLACEHOLDER.to_string()),
    );
    serde_json::to_string(&value)
        .map(Some)
        .map_err(|e| e.to_string())
}

#[derive(Debug)]
struct DbConnectionCustomizer;

impl r2d2::CustomizeConnection<Connection, rusqlite::Error> for DbConnectionCustomizer {
    fn on_acquire(&self, conn: &mut Connection) -> Result<(), rusqlite::Error> {
        conn.execute_batch(
            "PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16000;",
        )
    }
}

impl Database {
    pub fn new(db_path: &std::path::PathBuf) -> Result<Self, String> {
        // 首次创建数据库文件时即以 0o600 权限初始化，避免出现短暂的全局可读窗口。
        if !db_path.exists() {
            let mut opts = std::fs::OpenOptions::new();
            opts.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            if let Ok(file) = opts.open(db_path) {
                drop(file);
            }
        }
        // Switch to WAL once, before the pool opens its connections in parallel: converting the journal mode needs
        // an exclusive lock that SQLite does not wait for with the busy handler, so eight connections racing to do
        // it logged "database is locked" on first start. The mode is persistent in the file.
        {
            let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
            conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL;")
                .map_err(|e| e.to_string())?;
        }
        let _ = crate::security::set_private_file_permissions(db_path);
        for suffix in ["-wal", "-shm"] {
            let sidecar = std::path::PathBuf::from(format!("{}{}", db_path.display(), suffix));
            if sidecar.exists() {
                let _ = crate::security::set_private_file_permissions(&sidecar);
            }
        }
        let manager = SqliteConnectionManager::file(db_path);
        let pool = Pool::builder()
            .max_size(8)
            .min_idle(Some(1))
            .connection_customizer(Box::new(DbConnectionCustomizer))
            .build(manager)
            .map_err(|e| e.to_string())?;
        Ok(Self { pool })
    }

    pub fn init_tables(&self) -> Result<(), String> {
        let mut conn = self.pool.get().map_err(|e| e.to_string())?;
        Self::ensure_schema_migrations_table(&conn)?;
        if Self::applied_schema_version(&conn)? >= CURRENT_SCHEMA_VERSION {
            // 仅在表结构已处于最新版本后再补充内置默认仓库，避免旧版库缺列报错
            Self::ensure_default_library_repo(&conn)?;
            let _ = crate::log::init_app_logs_table(&conn);
            return Ok(());
        }

        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        if Self::applied_schema_version(&tx)? >= CURRENT_SCHEMA_VERSION {
            drop(tx);
            Self::ensure_default_library_repo(&conn)?;
            let _ = crate::log::init_app_logs_table(&conn);
            return Ok(());
        }
        self.apply_schema_and_migrations(&tx)?;
        tx.commit().map_err(|e| e.to_string())?;

        // 将 Keychain/Vault 外部 I/O 移出 DDL 写锁事务，防止长锁竞争或回滚后状态撕裂
        self.migrate_plaintext_secrets_with_mode(&mut conn, false)
    }

    fn apply_schema_and_migrations(&self, conn: &Connection) -> Result<(), String> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS hosts (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                ip TEXT NOT NULL,
                port INTEGER DEFAULT 22,
                auth_type TEXT DEFAULT 'password',
                username TEXT DEFAULT 'root',
                password TEXT,
                private_key TEXT,
                os TEXT DEFAULT 'linux',
                tags TEXT DEFAULT '[]',
                group_id TEXT,
                remark TEXT DEFAULT '',
                status TEXT DEFAULT 'unknown',
                rdp_settings TEXT DEFAULT '{}',
                proxy_settings TEXT DEFAULT '{}',
                created_at TEXT DEFAULT (datetime('now', 'localtime')),
                updated_at TEXT DEFAULT (datetime('now', 'localtime'))
            );

            CREATE TABLE IF NOT EXISTS host_groups (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                parent_id TEXT,
                sort_order INTEGER DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS tags (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                color TEXT DEFAULT '#1677ff',
                icon TEXT DEFAULT ''
            );

            CREATE TABLE IF NOT EXISTS execution_history (
                id TEXT PRIMARY KEY,
                command TEXT NOT NULL,
                host_ids TEXT NOT NULL,
                host_count INTEGER,
                success_count INTEGER DEFAULT 0,
                fail_count INTEGER DEFAULT 0,
                started_at TEXT,
                completed_at TEXT,
                duration INTEGER DEFAULT 0,
                quick_action_id TEXT
            );

            CREATE TABLE IF NOT EXISTS commands (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                command TEXT NOT NULL,
                category TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                risk TEXT DEFAULT 'low',
                description TEXT DEFAULT '',
                platform TEXT DEFAULT 'linux',
                starred INTEGER DEFAULT 0,
                is_builtin INTEGER DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS scripts (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                language TEXT DEFAULT 'shell',
                category TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                risk TEXT DEFAULT 'low',
                description TEXT DEFAULT '',
                content TEXT DEFAULT '',
                parameters TEXT DEFAULT '[]',
                platform TEXT DEFAULT 'linux',
                starred INTEGER DEFAULT 0,
                is_builtin INTEGER DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS quick_actions (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                command TEXT NOT NULL,
                category TEXT DEFAULT '',
                shortcut TEXT,
                parameters TEXT DEFAULT '[]',
                sort_order INTEGER DEFAULT 0,
                starred INTEGER DEFAULT 0,
                description TEXT DEFAULT '',
                tags TEXT DEFAULT '[]',
                language TEXT DEFAULT 'shell',
                last_run_at TEXT DEFAULT '',
                last_status TEXT DEFAULT ''
            );

            CREATE TABLE IF NOT EXISTS github_repos (
                id TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                branch TEXT DEFAULT 'main',
                token TEXT,
                last_pulled_at TEXT,
                update_on_startup INTEGER DEFAULT 0,
                enabled INTEGER DEFAULT 1
            );

            CREATE TABLE IF NOT EXISTS danger_rules (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                pattern TEXT NOT NULL,
                enabled INTEGER DEFAULT 1,
                is_builtin INTEGER DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS execution_details (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                history_id TEXT NOT NULL,
                host_id TEXT NOT NULL,
                host_name TEXT DEFAULT '',
                status TEXT DEFAULT 'pending',
                output TEXT DEFAULT '',
                exit_code INTEGER DEFAULT 0,
                duration INTEGER DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS execution_cancellations (
                task_id TEXT PRIMARY KEY,
                cancelled_at TEXT DEFAULT (datetime('now', 'localtime'))
            );

            CREATE TABLE IF NOT EXISTS script_versions (
                id TEXT PRIMARY KEY,
                script_id TEXT NOT NULL,
                content TEXT NOT NULL,
                label TEXT NOT NULL,
                created_at TEXT DEFAULT (datetime('now', 'localtime'))
            );

            CREATE TABLE IF NOT EXISTS workflows (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT DEFAULT '',
                nodes TEXT DEFAULT '[]',
                connections TEXT DEFAULT '[]',
                status TEXT DEFAULT 'draft',
                created_at TEXT DEFAULT (datetime('now', 'localtime')),
                updated_at TEXT DEFAULT (datetime('now', 'localtime'))
            );

            CREATE TABLE IF NOT EXISTS general_settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS workflow_templates (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT DEFAULT '',
                nodes TEXT DEFAULT '[]',
                connections TEXT DEFAULT '[]',
                created_at TEXT DEFAULT (datetime('now', 'localtime'))
            );

            CREATE TABLE IF NOT EXISTS scheduled_tasks (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                cron TEXT NOT NULL,
                workflow_id TEXT NOT NULL,
                enabled INTEGER DEFAULT 1,
                last_run_at TEXT,
                next_run_at TEXT,
                created_at TEXT DEFAULT (datetime('now', 'localtime'))
            );

            -- Migration: drop credential_id from hosts table (if exists)
            -- SQLite doesn't support DROP COLUMN before 3.35.0, so use table rebuild

            CREATE TABLE IF NOT EXISTS ai_conversations (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                scope TEXT NOT NULL DEFAULT 'global',
                scope_id TEXT DEFAULT '',
                model TEXT DEFAULT '',
                created_at TEXT DEFAULT (datetime('now', 'localtime')),
                updated_at TEXT DEFAULT (datetime('now', 'localtime'))
            );

            CREATE TABLE IF NOT EXISTS ai_messages (
                id TEXT PRIMARY KEY,
                conversation_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL DEFAULT '',
                model TEXT DEFAULT '',
                tokens_used INTEGER DEFAULT 0,
                created_at TEXT DEFAULT (datetime('now', 'localtime')),
                FOREIGN KEY (conversation_id) REFERENCES ai_conversations(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_ai_messages_conversation ON ai_messages(conversation_id, created_at);

            CREATE TABLE IF NOT EXISTS ai_action_audit (
                id TEXT PRIMARY KEY,
                conversation_id TEXT DEFAULT '',
                session_id TEXT DEFAULT '',
                action_id TEXT NOT NULL,
                event TEXT NOT NULL,
                command TEXT NOT NULL,
                decision TEXT NOT NULL,
                risk_level TEXT NOT NULL,
                risk_score INTEGER NOT NULL,
                matched_rule TEXT DEFAULT '',
                reason TEXT DEFAULT '',
                host TEXT DEFAULT '',
                created_at TEXT DEFAULT (datetime('now', 'localtime'))
            );

            CREATE INDEX IF NOT EXISTS idx_ai_action_audit_action ON ai_action_audit(action_id, created_at);
            CREATE INDEX IF NOT EXISTS idx_execution_history_started ON execution_history(started_at DESC);
            CREATE INDEX IF NOT EXISTS idx_execution_details_history ON execution_details(history_id, host_name);
            CREATE INDEX IF NOT EXISTS idx_scheduled_tasks_enabled_next ON scheduled_tasks(enabled, next_run_at);
            ",
        )
        .map_err(|e| e.to_string())?;

        // Migrate: remove credential_id column from hosts if it still exists
        let has_credential_id: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name='credential_id'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;

        if has_credential_id {
            conn.execute_batch(
                "
                CREATE TABLE hosts_new (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    ip TEXT NOT NULL,
                    port INTEGER DEFAULT 22,
                    auth_type TEXT DEFAULT 'password',
                    username TEXT DEFAULT 'root',
                    password TEXT,
                    private_key TEXT,
                    os TEXT DEFAULT 'linux',
                    tags TEXT DEFAULT '[]',
                    group_id TEXT,
                    remark TEXT DEFAULT '',
                    status TEXT DEFAULT 'unknown',
                    rdp_settings TEXT DEFAULT '{}',
                    proxy_settings TEXT DEFAULT '{}',
                    created_at TEXT DEFAULT (datetime('now', 'localtime')),
                    updated_at TEXT DEFAULT (datetime('now', 'localtime'))
                );
                INSERT INTO hosts_new SELECT id, name, ip, port, auth_type, 'root' as username, NULL as password, NULL as private_key, os, tags, group_id, remark, status, '{}', '{}', created_at, updated_at FROM hosts;
                DROP TABLE hosts;
                ALTER TABLE hosts_new RENAME TO hosts;
                "
            ).map_err(|e| format!("migration failed: {}", e))?;
        }

        // Drop credentials table if it exists
        conn.execute_batch("DROP TABLE IF EXISTS credentials;")
            .map_err(|e| e.to_string())?;

        // Add icon column to tags if missing
        let has_icon: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('tags') WHERE name='icon'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_icon {
            conn.execute_batch("ALTER TABLE tags ADD COLUMN icon TEXT DEFAULT '';")
                .map_err(|e| e.to_string())?;
        }

        // Migrate: add username/password/private_key columns to hosts if missing
        let has_username: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name='username'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_username {
            conn.execute_batch("ALTER TABLE hosts ADD COLUMN username TEXT DEFAULT 'root';")
                .map_err(|e| e.to_string())?;
        }

        let has_password: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name='password'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_password {
            conn.execute_batch("ALTER TABLE hosts ADD COLUMN password TEXT;")
                .map_err(|e| e.to_string())?;
        }

        let has_private_key: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name='private_key'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_private_key {
            conn.execute_batch("ALTER TABLE hosts ADD COLUMN private_key TEXT;")
                .map_err(|e| e.to_string())?;
        }

        // Add jump_chain column to hosts if missing
        let has_jump_chain: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name='jump_chain'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_jump_chain {
            conn.execute_batch("ALTER TABLE hosts ADD COLUMN jump_chain TEXT DEFAULT '[]';")
                .map_err(|e| e.to_string())?;
        }

        let has_rdp_settings: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name='rdp_settings'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_rdp_settings {
            conn.execute_batch("ALTER TABLE hosts ADD COLUMN rdp_settings TEXT DEFAULT '{}';")
                .map_err(|e| e.to_string())?;
        }

        let has_proxy_settings: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('hosts') WHERE name='proxy_settings'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_proxy_settings {
            conn.execute_batch("ALTER TABLE hosts ADD COLUMN proxy_settings TEXT DEFAULT '{}';")
                .map_err(|e| e.to_string())?;
        }

        // Migrate: add new columns to quick_actions if missing
        let has_qa_starred: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('quick_actions') WHERE name='starred'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_qa_starred {
            conn.execute_batch("ALTER TABLE quick_actions ADD COLUMN starred INTEGER DEFAULT 0;")
                .map_err(|e| e.to_string())?;
        }

        let has_qa_description: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('quick_actions') WHERE name='description'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_qa_description {
            conn.execute_batch("ALTER TABLE quick_actions ADD COLUMN description TEXT DEFAULT '';")
                .map_err(|e| e.to_string())?;
        }

        let has_qa_tags: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('quick_actions') WHERE name='tags'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_qa_tags {
            conn.execute_batch("ALTER TABLE quick_actions ADD COLUMN tags TEXT DEFAULT '[]';")
                .map_err(|e| e.to_string())?;
        }

        let has_qa_language: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('quick_actions') WHERE name='language'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_qa_language {
            conn.execute_batch(
                "ALTER TABLE quick_actions ADD COLUMN language TEXT DEFAULT 'shell';",
            )
            .map_err(|e| e.to_string())?;
        }

        let has_qa_last_run_at: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('quick_actions') WHERE name='last_run_at'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_qa_last_run_at {
            conn.execute_batch("ALTER TABLE quick_actions ADD COLUMN last_run_at TEXT DEFAULT '';")
                .map_err(|e| e.to_string())?;
        }

        let has_qa_last_status: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('quick_actions') WHERE name='last_status'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_qa_last_status {
            conn.execute_batch("ALTER TABLE quick_actions ADD COLUMN last_status TEXT DEFAULT '';")
                .map_err(|e| e.to_string())?;
        }

        // Migrate: add quick_action_id column to execution_history if missing
        let has_eh_qa_id: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('execution_history') WHERE name='quick_action_id'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_eh_qa_id {
            conn.execute_batch("ALTER TABLE execution_history ADD COLUMN quick_action_id TEXT;")
                .map_err(|e| e.to_string())?;
        }

        // Migrate repository sync startup-update flag from the legacy pull_strategy column.
        let has_repo_update_on_startup: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('github_repos') WHERE name='update_on_startup'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_repo_update_on_startup {
            conn.execute_batch(
                "ALTER TABLE github_repos ADD COLUMN update_on_startup INTEGER DEFAULT 0;",
            )
            .map_err(|e| e.to_string())?;

            let has_legacy_pull_strategy: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('github_repos') WHERE name='pull_strategy'",
                    [],
                    |row| row.get::<_, i32>(0),
                )
                .unwrap_or(0)
                > 0;
            if has_legacy_pull_strategy {
                conn.execute_batch(
                    "UPDATE github_repos SET update_on_startup = CASE
                        WHEN pull_strategy IN ('daily', 'weekly') THEN 1
                        ELSE 0
                    END;",
                )
                .map_err(|e| e.to_string())?;
            }
        }
        // RAG tables
        crate::db::schema::init_rag_tables(conn)?;
        conn.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_rag_chunks_collection_pos ON rag_chunks(collection_id, position DESC);
            CREATE INDEX IF NOT EXISTS idx_rag_chunks_position ON rag_chunks(position DESC);
            CREATE INDEX IF NOT EXISTS idx_rag_collections_scope ON rag_collections(scope, scope_id, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_github_repos_startup ON github_repos(enabled, update_on_startup);
            CREATE INDEX IF NOT EXISTS idx_script_versions_script_created ON script_versions(script_id, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_ai_conversations_scope_updated ON ai_conversations(scope, scope_id, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_hosts_group_id ON hosts(group_id);
            CREATE INDEX IF NOT EXISTS idx_host_groups_parent_id ON host_groups(parent_id);
            CREATE INDEX IF NOT EXISTS idx_hosts_name ON hosts(name);
            ",
        )
        .map_err(|e| e.to_string())?;

        // MCP tables
        crate::db::schema::init_mcp_tables(conn)?;

        // 云管理模块数据表与索引
        crate::db::schema::init_cloud_tables(conn)?;

        // 兼容已创建旧云表升级：补齐内网 IP 偏好与临时安全组撤销跟踪列
        for (table, col, ddl) in [
            (
                "cloud_host_links",
                "prefer_private_ip",
                "ALTER TABLE cloud_host_links ADD COLUMN prefer_private_ip INTEGER NOT NULL DEFAULT 0;",
            ),
            (
                "cloud_temp_rules",
                "remote_rule_id",
                "ALTER TABLE cloud_temp_rules ADD COLUMN remote_rule_id TEXT NOT NULL DEFAULT '';",
            ),
            (
                "cloud_temp_rules",
                "revoke_attempts",
                "ALTER TABLE cloud_temp_rules ADD COLUMN revoke_attempts INTEGER NOT NULL DEFAULT 0;",
            ),
            (
                "cloud_temp_rules",
                "next_retry_at",
                "ALTER TABLE cloud_temp_rules ADD COLUMN next_retry_at TEXT;",
            ),
            (
                "cloud_temp_rules",
                "revoke_last_error",
                "ALTER TABLE cloud_temp_rules ADD COLUMN revoke_last_error TEXT NOT NULL DEFAULT '';",
            ),
        ] {
            let exists: bool = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?1"),
                    [col],
                    |row| row.get::<_, i32>(0),
                )
                .unwrap_or(0)
                > 0;
            if !exists {
                conn.execute_batch(ddl).map_err(|e| e.to_string())?;
            }
        }

        // source_repo_id column for repo sync tracking
        let has_cmd_source: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('commands') WHERE name='source_repo_id'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_cmd_source {
            conn.execute_batch("ALTER TABLE commands ADD COLUMN source_repo_id TEXT;")
                .map_err(|e| e.to_string())?;
        }

        // Add parameters column to commands if missing
        let has_cmd_params: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('commands') WHERE name='parameters'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_cmd_params {
            conn.execute_batch("ALTER TABLE commands ADD COLUMN parameters TEXT DEFAULT '[]';")
                .map_err(|e| e.to_string())?;
        }

        // Add url column to commands for remote script execution
        let has_cmd_url: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('commands') WHERE name='url'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_cmd_url {
            conn.execute_batch("ALTER TABLE commands ADD COLUMN url TEXT DEFAULT '';")
                .map_err(|e| e.to_string())?;
        }

        let has_script_source: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('scripts') WHERE name='source_repo_id'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_script_source {
            conn.execute_batch("ALTER TABLE scripts ADD COLUMN source_repo_id TEXT;")
                .map_err(|e| e.to_string())?;
        }

        // Add url column to scripts for remote script execution
        let has_script_url: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('scripts') WHERE name='url'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_script_url {
            conn.execute_batch("ALTER TABLE scripts ADD COLUMN url TEXT DEFAULT '';")
                .map_err(|e| e.to_string())?;
        }

        let has_qa_source: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('quick_actions') WHERE name='source_repo_id'",
                [],
                |row| row.get::<_, i32>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_qa_source {
            conn.execute_batch("ALTER TABLE quick_actions ADD COLUMN source_repo_id TEXT;")
                .map_err(|e| e.to_string())?;
        }

        conn.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_commands_source_repo ON commands(source_repo_id);
            CREATE INDEX IF NOT EXISTS idx_scripts_source_repo ON scripts(source_repo_id);
            CREATE INDEX IF NOT EXISTS idx_quick_actions_source_repo ON quick_actions(source_repo_id);
            ",
        )
        .map_err(|e| e.to_string())?;

        // App logs table
        crate::log::init_app_logs_table(conn)?;

        // 建表完成后再次确认默认仓库（覆盖全新建库的情况）
        Self::ensure_default_library_repo(conn)?;

        Self::record_schema_version(conn)?;

        Ok(())
    }

    fn ensure_schema_migrations_table(conn: &Connection) -> Result<(), String> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS schema_migrations (
                id TEXT PRIMARY KEY,
                version INTEGER NOT NULL,
                applied_at TEXT DEFAULT (datetime('now', 'localtime'))
            );
            ",
        )
        .map_err(|e| e.to_string())
    }

    /// 若 github_repos 表存在且为空，注入内置默认仓库。
    /// 表不存在（尚未建表）时跳过，留待后续建表完成后的下一次初始化补齐。
    fn ensure_default_library_repo(conn: &Connection) -> Result<(), String> {
        let exists: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='github_repos'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if exists == 0 {
            return Ok(());
        }
        let repo_count: i32 = conn
            .query_row("SELECT COUNT(*) FROM github_repos", [], |row| row.get(0))
            .unwrap_or(0);
        if repo_count > 0 {
            return Ok(());
        }
        conn.execute(
            "INSERT INTO github_repos (id, url, branch, token, last_pulled_at, update_on_startup, enabled)
             VALUES (?1, ?2, ?3, NULL, NULL, 1, 1)",
            rusqlite::params![
                DEFAULT_LIBRARY_REPO_ID,
                DEFAULT_LIBRARY_REPO_URL,
                DEFAULT_LIBRARY_REPO_BRANCH,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn applied_schema_version(conn: &Connection) -> Result<i64, String> {
        match conn.query_row(
            "SELECT version FROM schema_migrations WHERE id=?1",
            rusqlite::params![SCHEMA_MIGRATION_ID],
            |row| row.get(0),
        ) {
            Ok(version) => Ok(version),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
            Err(err) => Err(err.to_string()),
        }
    }

    fn record_schema_version(conn: &Connection) -> Result<(), String> {
        conn.execute(
            "
            INSERT INTO schema_migrations (id, version, applied_at)
            VALUES (?1, ?2, datetime('now', 'localtime'))
            ON CONFLICT(id) DO UPDATE SET
                version=excluded.version,
                applied_at=excluded.applied_at
            ",
            rusqlite::params![SCHEMA_MIGRATION_ID, CURRENT_SCHEMA_VERSION],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    pub fn migrate_plaintext_secrets_to_vault(&self) -> Result<(), String> {
        let mut conn = self.pool.get().map_err(|e| e.to_string())?;
        self.migrate_plaintext_secrets_with_mode(&mut conn, true)
    }

    fn migrate_plaintext_secrets_with_mode(
        &self,
        conn: &mut Connection,
        require_unlocked: bool,
    ) -> Result<(), String> {
        // 非 `real-vault` 构建若显式指向已有外部 `OPSBATCH_DATA_DIR`，禁止将真实库明文抹除到易失内存桩。
        if !cfg!(feature = "real-vault") {
            if let Some(dir) = std::env::var_os("OPSBATCH_DATA_DIR").filter(|d| !d.is_empty()) {
                if std::path::Path::new(&dir).exists() {
                    log::warn!(
                        "非 real-vault 构建检测到已有外部 OPSBATCH_DATA_DIR，跳过明文凭据擦除迁移"
                    );
                    return Ok(());
                }
            }
        }

        let mut updates: Vec<(&'static str, String)> = Vec::new();
        let mut settings_updates: Vec<(&'static str, String, String)> = Vec::new();
        let mut repo_ids: Vec<String> = Vec::new();

        {
            let mut stmt = conn
                .prepare(
                    "SELECT id, password, private_key, rdp_settings, proxy_settings FROM hosts",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (id, password, private_key, rdp_settings, proxy_settings) =
                    row.map_err(|e| e.to_string())?;
                if let Some(mut secret) =
                    password.filter(|value| !value.is_empty() && value != SECRET_PLACEHOLDER)
                {
                    let res = crate::keychain::store_host_password(&id, &secret);
                    crate::security::zeroize_string(&mut secret);
                    if let Err(error) = res {
                        if !require_unlocked && crate::keychain::is_locked_error_message(&error) {
                            return Ok(());
                        }
                        return Err(error);
                    }
                    updates.push(("password", id.clone()));
                }
                if let Some(mut secret) =
                    private_key.filter(|value| !value.is_empty() && value != SECRET_PLACEHOLDER)
                {
                    let res = crate::keychain::store_host_private_key(&id, &secret);
                    crate::security::zeroize_string(&mut secret);
                    if let Err(error) = res {
                        if !require_unlocked && crate::keychain::is_locked_error_message(&error) {
                            return Ok(());
                        }
                        return Err(error);
                    }
                    updates.push(("private_key", id.clone()));
                }
                match migrate_json_secret_to_keychain(
                    &id,
                    rdp_settings,
                    "vncPassword",
                    crate::keychain::store_host_vnc_password,
                ) {
                    Ok(Some(updated)) => {
                        settings_updates.push(("rdp_settings", id.clone(), updated));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if !require_unlocked && crate::keychain::is_locked_error_message(&error) {
                            return Ok(());
                        }
                        return Err(error);
                    }
                }
                match migrate_json_secret_to_keychain(
                    &id,
                    proxy_settings,
                    "password",
                    crate::keychain::store_host_proxy_password,
                ) {
                    Ok(Some(updated)) => {
                        settings_updates.push(("proxy_settings", id.clone(), updated));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if !require_unlocked && crate::keychain::is_locked_error_message(&error) {
                            return Ok(());
                        }
                        return Err(error);
                    }
                }
            }
        }

        {
            let mut stmt = conn
                .prepare("SELECT id, token FROM github_repos")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (id, token) = row.map_err(|e| e.to_string())?;
                if let Some(mut secret) =
                    token.filter(|value| !value.is_empty() && value != SECRET_PLACEHOLDER)
                {
                    let res = crate::keychain::store_github_token(&id, &secret);
                    crate::security::zeroize_string(&mut secret);
                    if let Err(error) = res {
                        if !require_unlocked && crate::keychain::is_locked_error_message(&error) {
                            return Ok(());
                        }
                        return Err(error);
                    }
                    repo_ids.push(id);
                }
            }
        }

        if updates.is_empty() && settings_updates.is_empty() && repo_ids.is_empty() {
            return Ok(());
        }

        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        for (column, id) in updates {
            let sql = format!("UPDATE hosts SET {}=?1 WHERE id=?2", column);
            tx.execute(&sql, rusqlite::params![SECRET_PLACEHOLDER, id])
                .map_err(|e| e.to_string())?;
        }
        for (column, id, value) in settings_updates {
            let sql = format!("UPDATE hosts SET {}=?1 WHERE id=?2", column);
            tx.execute(&sql, rusqlite::params![value, id])
                .map_err(|e| e.to_string())?;
        }
        for id in repo_ids {
            tx.execute(
                "UPDATE github_repos SET token=?1 WHERE id=?2",
                rusqlite::params![SECRET_PLACEHOLDER, id],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    }
}

#[cfg(all(test, not(feature = "real-vault")))]
mod security_tests {
    use super::*;

    #[test]
    fn database_file_uses_0600_on_unix_and_migration_returns_early_when_locked() {
        let db_path =
            std::env::temp_dir().join(format!("opsbatch-sec-db-{}.db", uuid::Uuid::new_v4()));
        let db = Database::new(&db_path).expect("open db");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        db.init_tables().expect("init tables");

        let mut conn = db.pool.get().expect("conn");
        conn.execute(
            "INSERT INTO hosts (id, name, ip, password) VALUES ('h-lock', 'H', '1.2.3.4', 'plain-pw')",
            [],
        )
        .expect("insert host");
        conn.execute(
            "INSERT INTO github_repos (id, url, token) VALUES ('r-lock', 'https://example.com/r.git', 'plain-tok')",
            [],
        )
        .expect("insert repo");

        crate::keychain::lock_local_vault();
        let res = db.migrate_plaintext_secrets_with_mode(&mut conn, false);
        crate::keychain::unlock_local_vault(None).expect("restore unlock");
        assert!(res.is_ok());

        let pw: String = conn
            .query_row("SELECT password FROM hosts WHERE id='h-lock'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let tok: String = conn
            .query_row(
                "SELECT token FROM github_repos WHERE id='r-lock'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pw, "plain-pw");
        assert_eq!(tok, "plain-tok");

        drop(conn);
        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}-wal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", db_path.display()));
    }
}

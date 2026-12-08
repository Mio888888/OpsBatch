//! Tables owned by crates built on top of ops-core (RAG, MCP). They live here so a single `init_tables` can create
//! the whole schema without ops-core depending on those crates.

pub fn init_rag_tables(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS rag_collections (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            scope TEXT NOT NULL DEFAULT 'global',
            scope_id TEXT DEFAULT '',
            document_count INTEGER DEFAULT 0,
            created_at TEXT DEFAULT (datetime('now', 'localtime'))
        );

        CREATE TABLE IF NOT EXISTS rag_chunks (
            id TEXT PRIMARY KEY,
            collection_id TEXT NOT NULL,
            content TEXT NOT NULL,
            heading TEXT DEFAULT '',
            heading_level INTEGER DEFAULT 0,
            position INTEGER DEFAULT 0,
            tokens TEXT DEFAULT '[]',
            FOREIGN KEY (collection_id) REFERENCES rag_collections(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_rag_chunks_collection ON rag_chunks(collection_id);
        ",
    )
    .map_err(|e| e.to_string())
}

pub fn init_mcp_tables(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS mcp_servers (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            transport TEXT NOT NULL DEFAULT 'stdio',
            command TEXT,
            args TEXT DEFAULT '[]',
            env TEXT DEFAULT '{}',
            url TEXT,
            enabled INTEGER DEFAULT 1,
            created_at TEXT DEFAULT (datetime('now', 'localtime'))
        );
        ",
    )
    .map_err(|e| e.to_string())
}

/// 初始化云管理模块所需的数据库表与索引（账号、实例缓存、主机纳管关联、操作审计与临时安全组放行规则）。
pub fn init_cloud_tables(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS cloud_accounts (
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

        CREATE TABLE IF NOT EXISTS cloud_instances (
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

        CREATE TABLE IF NOT EXISTS cloud_host_links (
            host_id TEXT PRIMARY KEY REFERENCES hosts(id) ON DELETE CASCADE,
            account_id TEXT NOT NULL REFERENCES cloud_accounts(id) ON DELETE CASCADE,
            region TEXT NOT NULL,
            instance_id TEXT NOT NULL,
            follow_ip INTEGER DEFAULT 1,
            prefer_private_ip INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS cloud_operations (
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

        CREATE TABLE IF NOT EXISTS cloud_temp_rules (
            id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL REFERENCES cloud_accounts(id) ON DELETE CASCADE,
            region TEXT NOT NULL,
            instance_id TEXT NOT NULL DEFAULT '',
            security_group_id TEXT NOT NULL,
            direction TEXT NOT NULL DEFAULT 'ingress',
            protocol TEXT NOT NULL DEFAULT 'tcp',
            port_range TEXT NOT NULL,
            cidr TEXT NOT NULL,
            description TEXT DEFAULT '',
            expires_at TEXT NOT NULL,
            revoked INTEGER NOT NULL DEFAULT 0,
            revoked_at TEXT,
            remote_rule_id TEXT NOT NULL DEFAULT '',
            revoke_attempts INTEGER NOT NULL DEFAULT 0,
            next_retry_at TEXT,
            revoke_last_error TEXT NOT NULL DEFAULT '',
            created_at TEXT DEFAULT (datetime('now','localtime'))
        );

        CREATE INDEX IF NOT EXISTS idx_cloud_instances_account ON cloud_instances(account_id, gone);
        CREATE INDEX IF NOT EXISTS idx_cloud_links_instance ON cloud_host_links(account_id, region, instance_id);
        CREATE INDEX IF NOT EXISTS idx_cloud_ops_created ON cloud_operations(created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_cloud_ops_account_created ON cloud_operations(account_id, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_cloud_temp_rules_active ON cloud_temp_rules(revoked, expires_at);
        ",
    )
    .map_err(|e| e.to_string())
}

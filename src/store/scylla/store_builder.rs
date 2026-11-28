use crate::store::scylla::{ScyllaStore, ScyllaStoreInner, backend_error};
use crate::store::{Error, validate_identifier};
use scylla::client::session::Session as ScyllaSession;
use scylla::statement::{Consistency, SerialConsistency};
use std::collections::HashMap;
use std::sync::Arc;

const MAPPING_TABLE_SUFFIX: &str = "_ids";
const SCYLLA_MAX_IDENTIFIER_LEN: usize = 48;

fn validate_datacenter(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Error::Backend(format!(
            "invalid datacenter name {name:?}: must be 1-64 ASCII alphanumerics, '_', or '-'"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone)]
enum ReplicationStrategy {
    Simple(u8),
    NetworkTopology(HashMap<String, u8>),
}

impl ReplicationStrategy {
    fn as_cql(&self) -> Result<String, Error> {
        match self {
            Self::Simple(rf) => Ok(format!(
                "{{'class': 'SimpleStrategy', 'replication_factor': {rf}}}"
            )),
            Self::NetworkTopology(dcs) => {
                let mut dcs_str = String::new();
                for (dc, rf) in dcs {
                    validate_datacenter(dc)?;
                    dcs_str.push_str(&format!(", '{dc}': {rf}"));
                }
                Ok(format!("{{'class': 'NetworkTopologyStrategy'{dcs_str}}}"))
            }
        }
    }
}

#[derive(Debug)]
pub struct ScyllaStoreBuilder {
    session: Arc<ScyllaSession>,
    keyspace_name: String,
    table_name: String,
    replication_strategy: ReplicationStrategy,
    create_table: bool,
}

impl ScyllaStoreBuilder {
    pub fn new(session: Arc<ScyllaSession>) -> Self {
        Self {
            session,
            keyspace_name: "ruts".to_string(),
            table_name: "t_sessions".to_string(),
            replication_strategy: ReplicationStrategy::Simple(1),
            create_table: false,
        }
    }

    pub fn keyspace_name(mut self, name: impl Into<String>) -> Result<Self, Error> {
        let name = name.into();
        validate_identifier(&name, SCYLLA_MAX_IDENTIFIER_LEN)?;
        self.keyspace_name = name;
        Ok(self)
    }

    /// Sets the data table's name. The id-mapping table is named by appending
    /// `_ids`, so the name given here must leave room for that suffix.
    pub fn table_name(mut self, name: impl Into<String>) -> Result<Self, Error> {
        let name = name.into();
        validate_identifier(&name, SCYLLA_MAX_IDENTIFIER_LEN)?;
        validate_identifier(
            &format!("{name}{MAPPING_TABLE_SUFFIX}"),
            SCYLLA_MAX_IDENTIFIER_LEN,
        )?;
        self.table_name = name;
        Ok(self)
    }

    pub fn simple_strategy(mut self, replication_factor: u8) -> Self {
        self.replication_strategy = ReplicationStrategy::Simple(replication_factor);
        self
    }

    pub fn network_topology_strategy(
        mut self,
        datacenter: impl Into<String>,
        replication_factor: u8,
    ) -> Self {
        if let ReplicationStrategy::NetworkTopology(ref mut dcs) = self.replication_strategy {
            dcs.insert(datacenter.into(), replication_factor);
        } else {
            let mut dcs = HashMap::new();
            dcs.insert(datacenter.into(), replication_factor);
            self.replication_strategy = ReplicationStrategy::NetworkTopology(dcs);
        }
        self
    }

    pub fn create_table(mut self, create: bool) -> Self {
        self.create_table = create;
        self
    }

    pub async fn build(self) -> Result<ScyllaStore, Error> {
        let data = format!("{}.{}", self.keyspace_name, self.table_name);
        let ids = format!(
            "{}.{}{}",
            self.keyspace_name, self.table_name, MAPPING_TABLE_SUFFIX
        );

        if self.create_table {
            let replication_cql = self.replication_strategy.as_cql()?;
            self.session
                .query_unpaged(
                    format!(
                        "create keyspace if not exists {} with replication = {replication_cql}",
                        self.keyspace_name,
                    ),
                    (),
                )
                .await
                .map_err(backend_error)?;

            self.session
                .query_unpaged(
                    format!(
                        "create table if not exists {ids} (
                            cookie_id text primary key,
                            mapping_id text
                        ) with compaction = {{'class': 'LeveledCompactionStrategy'}}"
                    ),
                    (),
                )
                .await
                .map_err(backend_error)?;

            self.session
                .query_unpaged(
                    format!(
                        "create table if not exists {data} (
                            mapping_id text,
                            field text,
                            value blob,
                            hot_cache_ttl bigint,
                            primary key (mapping_id, field)
                        ) with compaction = {{'class': 'LeveledCompactionStrategy'}}"
                    ),
                    (),
                )
                .await
                .map_err(backend_error)?;
        }

        let prepare = |cql: String, serial: bool| {
            let session = Arc::clone(&self.session);
            async move {
                let mut st = session.prepare(cql).await.map_err(backend_error)?;
                st.set_consistency(Consistency::LocalQuorum);
                if serial {
                    st.set_serial_consistency(Some(SerialConsistency::LocalSerial));
                }
                Ok::<_, Error>(st)
            }
        };

        let prepare_base = async {
            tokio::try_join!(
                prepare(
                    format!("select mapping_id, ttl(mapping_id) from {ids} where cookie_id = ?"),
                    false,
                ),
                prepare(
                    format!("insert into {ids} (cookie_id, mapping_id) values (?, ?) using ttl ?"),
                    false,
                ),
                prepare(
                    format!("select value from {data} where mapping_id = ? and field = ?"),
                    false,
                ),
                prepare(
                    format!(
                        "select writetime(value) from {data} where mapping_id = ? and field = ?"
                    ),
                    false,
                ),
                prepare(
                    format!("select field, value from {data} where mapping_id = ?"),
                    false,
                ),
                prepare(
                    format!(
                        "select value, hot_cache_ttl from {data} where mapping_id = ? and field = ?"
                    ),
                    false,
                ),
                prepare(
                    format!(
                        "insert into {data} (mapping_id, field, value, hot_cache_ttl) values (?, ?, ?, ?) using ttl ?"
                    ),
                    false,
                ),
                prepare(
                    format!(
                        "update {data} using ttl ? set value = ?, hot_cache_ttl = ? where mapping_id = ? and field = ? if value = ?"
                    ),
                    true,
                ),
                prepare(
                    format!("delete from {data} where mapping_id = ? and field = ?"),
                    false,
                ),
                prepare(format!("delete from {ids} where cookie_id = ?"), false),
                prepare(format!("delete from {data} where mapping_id = ?"), false),
            )
        };

        #[cfg(feature = "layered-store")]
        let (
            (
                select_mapping_id_stmt,
                insert_mapping_id_stmt,
                select_field_stmt,
                select_field_exists_stmt,
                select_all_stmt,
                select_field_with_meta_stmt,
                insert_with_ttl_stmt,
                expire_field_stmt,
                delete_field_stmt,
                delete_mapping_id_stmt,
                delete_partition_stmt,
            ),
            select_all_with_meta_stmt,
        ) = tokio::try_join!(
            prepare_base,
            prepare(
                format!(
                    "select field, value, hot_cache_ttl, ttl(value) from {data} where mapping_id = ?"
                ),
                false,
            ),
        )?;

        #[cfg(not(feature = "layered-store"))]
        let (
            select_mapping_id_stmt,
            insert_mapping_id_stmt,
            select_field_stmt,
            select_field_exists_stmt,
            select_all_stmt,
            select_field_with_meta_stmt,
            insert_with_ttl_stmt,
            expire_field_stmt,
            delete_field_stmt,
            delete_mapping_id_stmt,
            delete_partition_stmt,
        ) = prepare_base.await?;

        Ok(ScyllaStore {
            inner: Arc::new(ScyllaStoreInner {
                session: self.session,
                select_mapping_id_stmt,
                insert_mapping_id_stmt,
                delete_mapping_id_stmt,
                select_field_stmt,
                select_field_exists_stmt,
                select_all_stmt,
                #[cfg(feature = "layered-store")]
                select_all_with_meta_stmt,
                select_field_with_meta_stmt,
                insert_with_ttl_stmt,
                expire_field_stmt,
                delete_field_stmt,
                delete_partition_stmt,
            }),
        })
    }
}

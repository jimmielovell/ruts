mod lua;

use crate::Id;
#[cfg(feature = "layered-store")]
use crate::store::redis::lua::SET_MULTIPLE_SCRIPT;
use crate::store::redis::lua::{
    EXPIRE_FIELD_SCRIPT, RENAME_SCRIPT, SET_AND_RENAME_SCRIPT, SET_SCRIPT,
};
use crate::store::{Error, SessionMap, SessionStore, Ttl, deserialize_value, serialize_value};
use fred::clients::Pool;
use fred::interfaces::{HashesInterface, KeysInterface, LuaInterface};
use fred::types::scripts::Script;
use fred::types::{FromValue, MultipleKeys, MultipleValues};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::sync::Arc;

#[cfg(feature = "layered-store")]
use fred::types::Value;

/// A redis session store implementation.
///
/// It uses a Redis Hash to manage session data, natively mapping session
/// liveness to the existence of its fields.
///
/// # Redis Version Requirements
///
/// This implementation relies on Redis 7.4+ field-level expiration
/// ([HEXPIRE](https://redis.io/docs/latest/commands/hexpire/)). The session is
/// purged by Redis once its last field expires.
///
/// # Redis Cluster
///
/// A session is stored under `{abcd}efgh…`: its id, with the first four
/// characters as a hash tag. The ids `regenerate` and `prepare_regenerate` hand
/// out keep those four characters, so `set_and_rename` and `rename_session_id`
/// touch two keys in one slot and stay a single atomic script. Calling either
/// directly with two unrelated ids fails with `CROSSSLOT` on a cluster.
///
/// Scripts are loaded into every primary when the store is built, and again
/// on any node that answers `NOSCRIPT`.
#[derive(Debug)]
pub struct RedisStore<C = Pool> {
    client: Arc<C>,
}

impl<C> Clone for RedisStore<C> {
    fn clone(&self) -> Self {
        Self {
            client: Arc::clone(&self.client),
        }
    }
}

impl<C> RedisStore<C>
where
    C: HashesInterface + KeysInterface + LuaInterface + Send + Sync,
{
    pub async fn new(client: Arc<C>) -> Result<Self, Error> {
        load_scripts(&*client).await?;
        Ok(Self { client })
    }

    pub async fn reload_scripts(&self) -> Result<(), Error> {
        load_scripts(&*self.client).await
    }

    async fn write_raw(
        &self,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> Result<(), Error> {
        if field_ttl.is_zero() {
            let _: bool = self.client.hdel(session_id, field).await?;
            return Ok(());
        }

        let _: () = evalsha(
            &*self.client,
            &SET_SCRIPT,
            || session_id,
            || (field, value, i64::from(field_ttl)),
        )
        .await?;

        Ok(())
    }

    async fn write_and_rename_raw(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> Result<(), Error> {
        let applied: i64 = evalsha(
            &*self.client,
            &SET_AND_RENAME_SCRIPT,
            || vec![old_session_id, new_session_id],
            || (field, value, i64::from(field_ttl)),
        )
        .await?;

        if applied == 0 {
            return Err(Error::Backend(format!(
                "rename failed: target session {new_session_id} already exists"
            )));
        }

        Ok(())
    }
}

async fn load_scripts<C>(client: &C) -> Result<(), Error>
where
    C: HashesInterface + KeysInterface + LuaInterface + Send + Sync,
{
    let scripts: &[&Script] = &[
        &SET_SCRIPT,
        &SET_AND_RENAME_SCRIPT,
        &RENAME_SCRIPT,
        &EXPIRE_FIELD_SCRIPT,
        #[cfg(feature = "layered-store")]
        &SET_MULTIPLE_SCRIPT,
    ];

    for script in scripts {
        if let Some(lua) = script.lua() {
            let _: () = client.script_load_cluster(lua.clone()).await?;
        }
    }
    Ok(())
}

async fn evalsha<C, R, K, V, FK, FV>(
    client: &C,
    script: &Script,
    make_keys: FK,
    make_args: FV,
) -> Result<R, fred::error::Error>
where
    C: LuaInterface + Send + Sync,
    R: FromValue,
    K: Into<MultipleKeys> + Send,
    V: TryInto<MultipleValues> + Send,
    V::Error: Into<fred::error::Error> + Send,
    FK: Fn() -> K + Send,
    FV: Fn() -> V + Send,
{
    match script.evalsha(client, make_keys(), make_args()).await {
        Err(err) if err.details().starts_with("NOSCRIPT") => {
            if let Some(lua) = script.lua() {
                let _: () = client.script_load_cluster(lua.clone()).await?;
            }
            script.evalsha(client, make_keys(), make_args()).await
        }
        result => result,
    }
}

impl<C> SessionStore for RedisStore<C>
where
    C: HashesInterface + KeysInterface + LuaInterface + Send + Sync + 'static,
{
    type WriteTtl = Ttl;

    async fn get<T>(&self, session_id: &Id, field: &str) -> Result<Option<T>, Error>
    where
        T: Send + Sync + DeserializeOwned,
    {
        let value = self
            .client
            .hget::<Option<Vec<u8>>, _, _>(session_id, field.as_bytes())
            .await?;

        match value {
            Some(bytes) => Ok(Some(deserialize_value::<T>(&bytes)?)),
            None => Ok(None),
        }
    }

    async fn get_all(&self, session_id: &Id) -> Result<Option<SessionMap>, Error> {
        let result = self
            .client
            .hgetall::<Option<HashMap<String, Vec<u8>>>, _>(session_id)
            .await?;

        let map = match result {
            Some(map) if !map.is_empty() => map,
            _ => return Ok(None),
        };

        Ok(Some(SessionMap::new(map)))
    }

    async fn set<T>(
        &self,
        session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: impl Into<Ttl> + Send,
    ) -> Result<(), Error>
    where
        T: Send + Sync + Serialize,
    {
        let field_ttl = field_ttl.into();
        if field_ttl.is_zero() {
            let _: bool = self.client.hdel(session_id, field).await?;
            return Ok(());
        }

        let serialized_value = serialize_value(value)?;
        self.write_raw(session_id, field, &serialized_value, field_ttl)
            .await
    }

    async fn set_and_rename<T>(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &T,
        field_ttl: impl Into<Ttl> + Send,
    ) -> Result<(), Error>
    where
        T: Send + Sync + Serialize,
    {
        let field_ttl = field_ttl.into();
        let serialized_value = if field_ttl.is_zero() {
            Vec::new()
        } else {
            serialize_value(value)?
        };
        self.write_and_rename_raw(
            old_session_id,
            new_session_id,
            field,
            &serialized_value,
            field_ttl,
        )
        .await
    }

    async fn rename_session_id(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
    ) -> Result<bool, Error> {
        let result: i64 = evalsha(
            &*self.client,
            &RENAME_SCRIPT,
            || vec![old_session_id, new_session_id],
            || (),
        )
        .await?;

        Ok(result == 1)
    }

    async fn remove(&self, session_id: &Id, field: &str) -> Result<bool, Error> {
        let removed: bool = self.client.hdel(session_id, field).await?;
        Ok(removed)
    }

    async fn delete(&self, session_id: &Id) -> Result<bool, Error> {
        let deleted: i64 = self.client.del(session_id).await?;
        Ok(deleted > 0)
    }

    async fn expire_field(&self, session_id: &Id, field: &str, ttl: Ttl) -> Result<bool, Error> {
        let result: i64 = evalsha(
            &*self.client,
            &EXPIRE_FIELD_SCRIPT,
            || session_id,
            || (field, i64::from(ttl)),
        )
        .await?;

        Ok(result == 1)
    }
}

#[cfg(feature = "layered-store")]
impl<C> crate::store::LayeredHotStore for RedisStore<C>
where
    C: HashesInterface + KeysInterface + LuaInterface + Send + Sync + 'static,
{
    async fn set_raw(
        &self,
        session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> Result<(), Error> {
        self.write_raw(session_id, field, value, field_ttl).await
    }

    async fn set_and_rename_raw(
        &self,
        old_session_id: &Id,
        new_session_id: &Id,
        field: &str,
        value: &[u8],
        field_ttl: Ttl,
    ) -> Result<(), Error> {
        self.write_and_rename_raw(old_session_id, new_session_id, field, value, field_ttl)
            .await
    }

    async fn set_multiple(
        &self,
        session_id: &Id,
        pairs: &[(&str, &[u8], Ttl)],
    ) -> Result<(), Error> {
        if pairs.is_empty() {
            return Ok(());
        }

        let build_args = || {
            let mut args: Vec<Value> = Vec::with_capacity(pairs.len() * 3);
            for (field, value, ttl) in pairs {
                args.push((*field).into());
                args.push((*value).into());
                args.push(Value::Integer((*ttl).into()));
            }
            args
        };

        let _: () = evalsha(
            &*self.client,
            &SET_MULTIPLE_SCRIPT,
            || session_id,
            build_args,
        )
        .await?;

        Ok(())
    }
}

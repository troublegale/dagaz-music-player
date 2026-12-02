use crate::{
    ClientError, ServerConnection,
    downloads::{OfflineStore, search_text},
};
use dagaz_protocol::{Change, Entity, SnapshotPage, SyncPage, Track};
use sqlx::{Sqlite, Transaction};
use std::collections::{HashMap, HashSet};

fn storage(_: sqlx::Error) -> ClientError {
    ClientError::Storage
}

impl OfflineStore {
    pub async fn sync(&self, connection: &ServerConnection) -> Result<(), ClientError> {
        let Ok(_guard) = self.sync_lock.try_lock() else {
            return Ok(());
        };
        let state: Option<(String, String)> =
            sqlx::query_as("SELECT generation,cursor FROM sync_state WHERE id=1")
                .fetch_optional(&self.db)
                .await
                .map_err(storage)?;
        if let Some((generation, cursor)) = state {
            match self.changes(connection, &generation, cursor).await {
                Err(ClientError::MediaGone | ClientError::Conflict) => {}
                result => {
                    result?;
                    return self.finish_sync(connection).await;
                }
            }
        }
        self.snapshot(connection).await?;
        self.finish_sync(connection).await
    }

    async fn finish_sync(&self, connection: &ServerConnection) -> Result<(), ClientError> {
        self.remove_deleted_partials().await?;
        let ids: Vec<String> = sqlx::query_scalar("SELECT DISTINCT json_extract(c.payload,'$.artwork_id') FROM catalog c JOIN local_media m ON c.id=m.track WHERE c.kind='track' AND c.slot='live' AND c.deleted=0 AND json_extract(c.payload,'$.artwork_id') IS NOT NULL")
            .fetch_all(&self.db).await.map_err(storage)?;
        for id in ids {
            if let Ok(id) = id.parse() {
                self.save_cover(connection, id).await;
            }
        }
        Ok(())
    }

    async fn changes(
        &self,
        connection: &ServerConnection,
        generation: &str,
        mut cursor: String,
    ) -> Result<(), ClientError> {
        loop {
            let page: SyncPage = connection
                .catalog("changes", &[("cursor", &cursor)])
                .await?;
            if page.generation.to_string() != generation {
                return Err(ClientError::Conflict);
            }
            if page.has_more && page.next_cursor == cursor {
                return Err(ClientError::InvalidResponse);
            }
            let records = hydrate_playlists(connection, page.changes).await?;
            let mut tx = self.db.begin().await.map_err(storage)?;
            for record in records {
                apply(&mut tx, record, "live").await?;
            }
            sqlx::query("UPDATE sync_state SET cursor=? WHERE id=1")
                .bind(&page.next_cursor)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            tx.commit().await.map_err(storage)?;
            if !page.has_more {
                return Ok(());
            }
            cursor = page.next_cursor;
        }
    }

    async fn snapshot(&self, connection: &ServerConnection) -> Result<(), ClientError> {
        let slot = uuid::Uuid::new_v4().to_string();
        sqlx::query("DELETE FROM catalog WHERE slot<>'live'")
            .execute(&self.db)
            .await
            .map_err(storage)?;
        let mut cursor: Option<String> = None;
        let mut identity = None;
        let mut cursors = HashSet::new();
        let (generation, high) = loop {
            let filters = cursor.as_deref().map(|value| [("cursor", value)]);
            let page: SnapshotPage = connection
                .catalog(
                    "snapshot",
                    filters.as_slice().first().map_or(&[], |value| value),
                )
                .await?;
            let current = (page.generation, page.high_watermark);
            if identity.is_some_and(|earlier| earlier != current) {
                return Err(ClientError::Conflict);
            }
            identity = Some(current);
            let records = hydrate_playlists(connection, page.records).await?;
            let mut tx = self.db.begin().await.map_err(storage)?;
            for record in records {
                apply(&mut tx, record, &slot).await?;
            }
            tx.commit().await.map_err(storage)?;
            let Some(next) = page.next_cursor else {
                break current;
            };
            if !cursors.insert(next.clone()) {
                return Err(ClientError::InvalidResponse);
            }
            cursor = Some(next);
        };
        let mut tx = self.db.begin().await.map_err(storage)?;
        sqlx::query("UPDATE catalog SET deleted=1 WHERE slot='live'")
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        sqlx::query("INSERT OR REPLACE INTO catalog(kind,id,revision,payload,search,deleted,slot) SELECT kind,id,revision,payload,search,deleted,'live' FROM catalog WHERE slot=? AND payload IS NOT NULL")
            .bind(&slot).execute(&mut *tx).await.map_err(storage)?;
        sqlx::query("DELETE FROM catalog WHERE slot=?")
            .bind(&slot)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        sqlx::query("INSERT OR REPLACE INTO sync_state VALUES(1,?,?)")
            .bind(generation.to_string())
            .bind(format!("{generation}:{high}"))
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        Ok(())
    }
}

async fn hydrate_playlists(
    connection: &ServerConnection,
    records: Vec<Change>,
) -> Result<Vec<Change>, ClientError> {
    let mut latest = HashMap::new();
    for mut item in records {
        if matches!(item.entity, Entity::Playlist) {
            latest.insert((3, item.entity_id), item);
        } else {
            // Stored separately so entity IDs never collide across namespaces.
            item.payload = if item.deleted { None } else { item.payload };
            let kind = match item.entity {
                Entity::Track => 0,
                Entity::Artist => 1,
                Entity::Album => 2,
                _ => continue,
            };
            latest.insert((kind, item.entity_id), item);
        }
    }
    let mut records: Vec<_> = latest.into_values().collect();
    records.sort_by_key(|record| record.sequence);
    for item in &mut records {
        if matches!(item.entity, Entity::Playlist) && !item.deleted {
            let playlist = connection.playlist(item.entity_id).await?;
            if playlist.revision != item.revision {
                return Err(ClientError::Conflict);
            }
            item.payload =
                Some(serde_json::to_value(playlist).map_err(|_| ClientError::InvalidResponse)?);
        }
    }
    Ok(records)
}

async fn apply(
    tx: &mut Transaction<'_, Sqlite>,
    record: Change,
    slot: &str,
) -> Result<(), ClientError> {
    let kind = match record.entity {
        Entity::Track => "track",
        Entity::Artist => "artist",
        Entity::Album => "album",
        Entity::Playlist => "playlist",
        _ => return Ok(()),
    };
    let payload = if record.deleted {
        None
    } else {
        Some(record.payload.ok_or(ClientError::InvalidResponse)?)
    };
    let mut search = String::new();
    if let Some(payload) = &payload {
        let id = record.entity_id.to_string();
        if payload.get("id").and_then(serde_json::Value::as_str) != Some(&id) {
            return Err(ClientError::InvalidResponse);
        }
        if kind == "track" {
            let track: Track = serde_json::from_value(payload.clone())
                .map_err(|_| ClientError::InvalidResponse)?;
            if track.revision != record.revision {
                return Err(ClientError::InvalidResponse);
            }
            search = search_text(&track);
        }
    }
    sqlx::query("INSERT INTO catalog(kind,id,revision,payload,search,deleted,slot) VALUES(?,?,?,?,?,?,?) ON CONFLICT(kind,id,slot) DO UPDATE SET revision=excluded.revision,payload=coalesce(excluded.payload,catalog.payload),search=CASE WHEN excluded.payload IS NULL THEN catalog.search ELSE excluded.search END,deleted=excluded.deleted WHERE excluded.revision>=catalog.revision")
        .bind(kind).bind(record.entity_id.to_string()).bind(record.revision).bind(payload.map(|value| value.to_string()))
        .bind(search).bind(record.deleted).bind(slot).execute(&mut **tx).await.map_err(storage)?;
    Ok(())
}

//! Network cards kept from adapted Windows images, so that they can be added
//! to any other Windows image without a PC that has the card.

use crate::{
    infrastructure::pxe::{
        windows_saved_nic::{read_boot_nics, WindowsNic},
        windows_super_candidate::{with_windows_volume, VolumeAccess},
    },
    state::AppState,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

/// Cards one image build can add.
pub const MAX_CARDS: usize = 16;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct SavedNetworkCard {
    pub id: i64,
    pub name: String,
    pub instance_id: String,
    /// The image the card was read from.
    pub source: String,
    pub saved_at: String,
}

/// What the WinPE installer needs to add a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardIdentity {
    pub id: i64,
    pub nic: WindowsNic,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveCardsRequest {
    pub image_id: String,
    pub snapshot: String,
}

pub async fn list(pool: &SqlitePool) -> Result<Vec<SavedNetworkCard>> {
    Ok(sqlx::query_as(
        "SELECT id, name, instance_id, source, saved_at FROM saved_network_cards ORDER BY name, instance_id",
    )
    .fetch_all(pool)
    .await?)
}

/// Returns whether the card existed.
pub async fn remove(pool: &SqlitePool, id: i64) -> Result<bool> {
    let result = sqlx::query("DELETE FROM saved_network_cards WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// The cards with these IDs, in the same order. Fails if one is missing.
pub async fn identities(pool: &SqlitePool, ids: &[i64]) -> Result<Vec<CardIdentity>> {
    let mut cards = Vec::with_capacity(ids.len());
    for id in ids {
        let (instance_id, name, hardware_ids, inf_sha256, registry) =
            sqlx::query_as::<_, (String, String, String, String, String)>(
                "SELECT instance_id, name, hardware_ids, inf_sha256, registry FROM saved_network_cards WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?
            .with_context(|| format!("saved network card {id} no longer exists"))?;
        cards.push(CardIdentity {
            id: *id,
            nic: WindowsNic {
                instance_id,
                name,
                hardware_ids: serde_json::from_str(&hardware_ids)
                    .context("saved network card is damaged")?,
                inf_sha256,
                registry,
            },
        });
    }
    Ok(cards)
}

/// Save every card the snapshot boots from, replacing older copies. The image
/// is only read, through a temporary clone. Returns the names of the cards.
pub async fn save_from_snapshot(
    state: &AppState,
    request: SaveCardsRequest,
) -> Result<Vec<String>> {
    let images = &state.application.images;
    let source = images
        .adaptation_source(&request.image_id, &request.snapshot)
        .await?;
    let leaf = source.name.rsplit('/').next().unwrap_or(&source.name);
    let clone = images
        .clone_for_servicing(
            &source.id,
            &request.snapshot,
            &format!("{leaf}-cards-{}", &Uuid::new_v4().simple().to_string()[..8]),
        )
        .await?;
    let nics = read_volume(state, &clone.name).await;
    let cleanup = images.delete_session_image(&clone.id, "preparing").await;
    if let Err(error) = cleanup {
        tracing::warn!(image = %clone.name, "could not remove the working copy: {error:#}");
    }
    let nics = nics?;
    ensure!(
        !nics.is_empty(),
        "this snapshot has no network card that is prepared for network boot"
    );
    let source = format!("{}@{}", source.name, request.snapshot);
    store(&state.db_pool, &nics, &source, true).await?;
    Ok(nics.into_iter().map(|nic| nic.name).collect())
}

/// Save the cards of a finished draft that are not saved yet. The caller owns
/// the draft and nothing else uses it.
pub(crate) async fn save_from_draft(state: &AppState, draft: &str, source: &str) -> Result<()> {
    let nics = read_volume(state, draft).await?;
    store(&state.db_pool, &nics, source, false).await
}

async fn read_volume(state: &AppState, volume: &str) -> Result<Vec<WindowsNic>> {
    let backend = state.application.image_backend.clone();
    let volume = volume.to_owned();
    tokio::task::spawn_blocking(move || {
        backend.settle_device_changes(&[&volume])?;
        let nics = std::cell::RefCell::new(Vec::new());
        ensure!(
            with_windows_volume(backend.as_ref(), &volume, VolumeAccess::ReadOnly, |root| {
                nics.replace(read_boot_nics(root)?);
                Ok(true)
            })?,
            "no Windows installation was found in the image"
        );
        Ok(nics.into_inner())
    })
    .await
    .context("network card reader failed")?
}

async fn store(pool: &SqlitePool, nics: &[WindowsNic], source: &str, replace: bool) -> Result<()> {
    let mut transaction = pool.begin().await?;
    for nic in nics {
        sqlx::query(
            "INSERT INTO saved_network_cards (instance_id, name, hardware_ids, inf_sha256, registry, source, saved_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(instance_id) DO UPDATE SET name = excluded.name, hardware_ids = excluded.hardware_ids,
                 inf_sha256 = excluded.inf_sha256, registry = excluded.registry, source = excluded.source,
                 saved_at = excluded.saved_at
             WHERE ?",
        )
        .bind(&nic.instance_id)
        .bind(&nic.name)
        .bind(serde_json::to_string(&nic.hardware_ids)?)
        .bind(&nic.inf_sha256)
        .bind(&nic.registry)
        .bind(source)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(replace)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) async fn store_card(pool: &SqlitePool, instance_id: &str, name: &str) -> i64 {
        let nic = WindowsNic {
            instance_id: instance_id.into(),
            name: name.into(),
            hardware_ids: vec![instance_id.rsplit_once('\\').unwrap().0.into()],
            inf_sha256: "ab".into(),
            registry: "Windows Registry Editor Version 5.00\n".into(),
        };
        store(pool, &[nic], "windows@installed", true)
            .await
            .unwrap();
        sqlx::query_scalar("SELECT id FROM saved_network_cards WHERE instance_id = ?")
            .bind(instance_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_card_is_saved_once_and_only_replaced_on_request() {
        let pool = crate::test_support::migrated_memory_pool().await;
        let id = store_card(&pool, r"PCI\VEN_10EC&DEV_8125\1", "Realtek").await;
        let card = |name: &str| WindowsNic {
            instance_id: r"pci\ven_10ec&dev_8125\1".into(),
            name: name.into(),
            hardware_ids: vec![r"PCI\VEN_10EC&DEV_8125".into()],
            inf_sha256: "cd".into(),
            registry: "new".into(),
        };
        store(&pool, &[card("Automatic")], "b", false)
            .await
            .unwrap();
        assert_eq!(
            identities(&pool, &[id]).await.unwrap()[0].nic.name,
            "Realtek"
        );
        store(&pool, &[card("Requested")], "b", true).await.unwrap();
        let cards = list(&pool).await.unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!((cards[0].id, cards[0].name.as_str()), (id, "Requested"));

        assert!(remove(&pool, id).await.unwrap());
        assert!(!remove(&pool, id).await.unwrap());
        assert!(identities(&pool, &[id]).await.is_err());
    }
}

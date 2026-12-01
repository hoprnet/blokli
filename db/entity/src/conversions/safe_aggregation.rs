//! Safe aggregation utilities using current-state database views

use std::collections::HashMap;

use hopr_types::primitive::{
    prelude::{HoprBalance, IntoEndian},
    primitives::Address,
};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};

use crate::{
    codegen::{hopr_safe_channels_allowance, hopr_safe_contract},
    views::{safe_contract_current, safe_owner_current, safe_threshold_current},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentSafe {
    pub address: Vec<u8>,
    pub module_address: Vec<u8>,
    pub chain_key: Vec<u8>,
    pub threshold: Option<String>,
}

fn current_safe_from_model(
    safe: safe_contract_current::Model,
    thresholds_by_address: &HashMap<Vec<u8>, String>,
) -> CurrentSafe {
    CurrentSafe {
        threshold: thresholds_by_address.get(&safe.address).cloned(),
        address: safe.address,
        module_address: safe.module_address,
        chain_key: safe.chain_key,
    }
}

/// Fetches the current threshold of the given safes, or of every safe when `safe_addresses` is `None`.
async fn fetch_thresholds_by_safe_address<C>(
    conn: &C,
    safe_addresses: Option<Vec<Vec<u8>>>,
) -> Result<HashMap<Vec<u8>, String>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    let mut query = safe_threshold_current::Entity::find();
    if let Some(safe_addresses) = safe_addresses {
        if safe_addresses.is_empty() {
            return Ok(HashMap::new());
        }
        query = query.filter(safe_threshold_current::Column::SafeAddress.is_in(safe_addresses));
    }
    Ok(query
        .all(conn)
        .await?
        .into_iter()
        .map(|row| (row.safe_address, row.threshold))
        .collect())
}

/// Attaches the current threshold to each of `safes`, fetching only their thresholds.
async fn with_thresholds<C>(
    conn: &C,
    safes: Vec<safe_contract_current::Model>,
) -> Result<Vec<CurrentSafe>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    let addresses = safes.iter().map(|safe| safe.address.clone()).collect();
    let thresholds_by_address = fetch_thresholds_by_safe_address(conn, Some(addresses)).await?;
    Ok(safes
        .into_iter()
        .map(|safe| current_safe_from_model(safe, &thresholds_by_address))
        .collect())
}

pub async fn fetch_safe_by_address<C>(conn: &C, safe_address: &[u8]) -> Result<Option<CurrentSafe>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    let safe = safe_contract_current::Entity::find()
        .filter(safe_contract_current::Column::Address.eq(safe_address.to_vec()))
        .one(conn)
        .await?;

    Ok(with_thresholds(conn, safe.into_iter().collect()).await?.pop())
}

pub async fn fetch_safes_by_owner<C>(conn: &C, owner_address: &[u8]) -> Result<Vec<CurrentSafe>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    let safe_addresses = safe_owner_current::Entity::find()
        .filter(safe_owner_current::Column::OwnerAddress.eq(owner_address.to_vec()))
        .order_by_asc(safe_owner_current::Column::SafeAddress)
        .all(conn)
        .await?
        .into_iter()
        .map(|row| row.safe_address)
        .collect::<Vec<_>>();

    if safe_addresses.is_empty() {
        return Ok(Vec::new());
    }

    let safes = safe_contract_current::Entity::find()
        .filter(safe_contract_current::Column::Address.is_in(safe_addresses))
        .order_by_asc(safe_contract_current::Column::Address)
        .all(conn)
        .await?;
    with_thresholds(conn, safes).await
}

pub async fn fetch_safes_by_chain_key<C>(conn: &C, chain_key: &[u8]) -> Result<Vec<CurrentSafe>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    let safes = safe_contract_current::Entity::find()
        .filter(safe_contract_current::Column::ChainKey.eq(chain_key.to_vec()))
        .order_by_asc(safe_contract_current::Column::Address)
        .all(conn)
        .await?;
    with_thresholds(conn, safes).await
}

pub async fn fetch_safe_addresses<C>(conn: &C, owner_address: Option<&[u8]>) -> Result<Vec<Vec<u8>>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    if let Some(owner_address) = owner_address {
        return Ok(safe_owner_current::Entity::find()
            .filter(safe_owner_current::Column::OwnerAddress.eq(owner_address.to_vec()))
            .order_by_asc(safe_owner_current::Column::SafeAddress)
            .all(conn)
            .await?
            .into_iter()
            .map(|row| row.safe_address)
            .collect());
    }

    Ok(safe_contract_current::Entity::find()
        .all(conn)
        .await?
        .into_iter()
        .map(|row| row.address)
        .collect())
}

pub async fn fetch_safe_threshold_by_address<C>(conn: &C, safe_address: &[u8]) -> Result<Option<String>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    Ok(safe_threshold_current::Entity::find()
        .filter(safe_threshold_current::Column::SafeAddress.eq(safe_address.to_vec()))
        .one(conn)
        .await?
        .map(|row| row.threshold))
}

pub async fn fetch_safe_owners<C>(conn: &C, safe_address: &[u8]) -> Result<Vec<Address>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    Ok(safe_owner_current::Entity::find()
        .filter(safe_owner_current::Column::SafeAddress.eq(safe_address.to_vec()))
        .order_by_asc(safe_owner_current::Column::OwnerAddress)
        .all(conn)
        .await?
        .into_iter()
        .filter_map(|row| Address::try_from(row.owner_address.as_slice()).ok())
        .collect())
}

/// Decodes the `allowance` column of `hopr_safe_channels_allowance` (a big-endian uint256).
///
/// # Errors
///
/// Returns an error when the stored value is not 32 bytes long.
pub fn safe_channels_allowance_from_bytes(bytes: &[u8]) -> Result<HoprBalance, DbErr> {
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| DbErr::Custom(format!("invalid allowance length: {}", bytes.len())))?;
    Ok(HoprBalance::from_be_bytes(bytes))
}

/// The stored wxHOPR allowance of a Safe to the Channels contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafeChannelsAllowance {
    /// The Safe is not indexed.
    NotIndexed,
    /// The Safe is indexed, but its allowance has not been read yet.
    NotRead,
    /// The stored allowance.
    Stored(HoprBalance),
}

/// Fetches the stored wxHOPR allowance of a Safe to the Channels contract.
pub async fn fetch_safe_channels_allowance<C>(conn: &C, safe_address: &[u8]) -> Result<SafeChannelsAllowance, DbErr>
where
    C: ConnectionTrait,
{
    let Some((_, allowance)) = hopr_safe_contract::Entity::find()
        .filter(hopr_safe_contract::Column::Address.eq(safe_address.to_vec()))
        .find_also_related(hopr_safe_channels_allowance::Entity)
        .one(conn)
        .await?
    else {
        return Ok(SafeChannelsAllowance::NotIndexed);
    };
    match allowance {
        Some(row) => Ok(SafeChannelsAllowance::Stored(safe_channels_allowance_from_bytes(
            &row.allowance,
        )?)),
        None => Ok(SafeChannelsAllowance::NotRead),
    }
}

pub async fn fetch_safe_owners_by_safe<C>(conn: &C) -> Result<HashMap<Vec<u8>, Vec<Address>>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    let rows = safe_owner_current::Entity::find()
        .order_by_asc(safe_owner_current::Column::SafeAddress)
        .order_by_asc(safe_owner_current::Column::OwnerAddress)
        .all(conn)
        .await?;

    let mut owners_by_safe: HashMap<Vec<u8>, Vec<Address>> = HashMap::new();
    for row in rows {
        if let Ok(owner_address) = Address::try_from(row.owner_address.as_slice()) {
            owners_by_safe.entry(row.safe_address).or_default().push(owner_address);
        }
    }

    Ok(owners_by_safe)
}

pub async fn fetch_safe_owners_for_safes<C>(
    conn: &C,
    safe_addresses: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, Vec<Address>>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    if safe_addresses.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = safe_owner_current::Entity::find()
        .filter(safe_owner_current::Column::SafeAddress.is_in(safe_addresses.to_vec()))
        .order_by_asc(safe_owner_current::Column::SafeAddress)
        .order_by_asc(safe_owner_current::Column::OwnerAddress)
        .all(conn)
        .await?;

    let mut owners_by_safe: HashMap<Vec<u8>, Vec<Address>> = HashMap::new();
    for row in rows {
        if let Ok(owner_address) = Address::try_from(row.owner_address.as_slice()) {
            owners_by_safe.entry(row.safe_address).or_default().push(owner_address);
        }
    }

    Ok(owners_by_safe)
}

pub async fn fetch_all_current_safes<C>(conn: &C) -> Result<Vec<CurrentSafe>, sea_orm::DbErr>
where
    C: ConnectionTrait,
{
    let thresholds_by_address = fetch_thresholds_by_safe_address(conn, None).await?;
    Ok(safe_contract_current::Entity::find()
        .all(conn)
        .await?
        .into_iter()
        .map(|safe| current_safe_from_model(safe, &thresholds_by_address))
        .collect())
}

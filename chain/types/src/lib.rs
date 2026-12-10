//! This crate contains various on-chain related modules and types.
use constants::{ERC_1820_DEPLOYER, ERC_1820_REGISTRY_DEPLOY_CODE, ETH_VALUE_FOR_ERC1820_DEPLOYER};
use hopr_bindings::{
    constants::{INIT_ADMIN_DELAY, INIT_TYPE_REGISTRATION_FEE},
    erc677_mock::ERC677Mock::{self, ERC677MockInstance},
    exports::alloy::{
        contract::Result as ContractResult,
        network::TransactionBuilder,
        primitives::{self, Address as AlloyAddress, aliases::U56},
        providers::Provider,
        rpc::types::TransactionRequest,
    },
    hopr_announcements::HoprAnnouncements::{self, HoprAnnouncementsInstance},
    hopr_channels::HoprChannels::{self, HoprChannelsInstance},
    hopr_node_management_module::HoprNodeManagementModule::{self, HoprNodeManagementModuleInstance},
    hopr_node_safe_migration::HoprNodeSafeMigration::HoprNodeSafeMigrationInstance,
    hopr_node_safe_registry::HoprNodeSafeRegistry::{self, HoprNodeSafeRegistryInstance},
    hopr_node_stake_factory::HoprNodeStakeFactory::{self, HoprNodeStakeFactoryInstance},
    hopr_service_registry::HoprServiceRegistry::{self, HoprServiceRegistryInstance},
    hopr_ticket_price_oracle::HoprTicketPriceOracle::{self, HoprTicketPriceOracleInstance},
    hopr_token::HoprToken::{self, HoprTokenInstance},
    hopr_winning_probability_oracle::HoprWinningProbabilityOracle::{self, HoprWinningProbabilityOracleInstance},
};
use hopr_types::{
    chain::ContractAddresses as HoprContractAddresses,
    crypto::keypairs::{ChainKeypair, Keypair},
    primitive::primitives::Address,
};
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};

pub mod actions;
pub mod chain_events;
pub mod channel;
pub mod constants;
pub mod curvy_tree;
pub mod errors;
// Various (mostly testing related) utility functions
pub mod utils;

/// Extension trait for converting between alloy and HOPR address types.
///
/// This trait provides convenient methods for converting between `hopr_bindings::exports::alloy::primitives::Address`
/// and `hopr_types::primitive::primitives::Address` types, eliminating verbose conversion boilerplate.
///
/// # Examples
///
/// ```rust,ignore
/// use blokli_chain_types::AlloyAddressExt;
///
/// // Convert alloy Address to HOPR Address
/// let alloy_addr: hopr_bindings::exports::alloy::primitives::Address = /* ... */;
/// let hopr_addr = alloy_addr.to_hopr_address();
///
/// // Convert HOPR Address to alloy Address
/// let hopr_addr: hopr_types::primitive::primitives::Address = /* ... */;
/// let alloy_addr = hopr_bindings::exports::alloy::primitives::Address::from_hopr_address(hopr_addr);
/// ```
pub trait AlloyAddressExt {
    /// Converts an alloy Address to a HOPR Address.
    fn to_hopr_address(self) -> Address;

    /// Creates an alloy Address from a HOPR Address.
    fn from_hopr_address(addr: Address) -> Self;
}

impl AlloyAddressExt for AlloyAddress {
    fn to_hopr_address(self) -> Address {
        Address::from(<[u8; 20]>::from(self))
    }

    fn from_hopr_address(addr: Address) -> Self {
        let address_bytes = <[u8; 20]>::try_from(addr.as_ref()).unwrap_or_default();
        AlloyAddress::from(address_bytes)
    }
}

/// Chain configuration containing blockchain-specific parameters.
///
/// This struct encapsulates chain-level configuration needed by the indexer and RPC operations.
/// Chain ID and contract addresses are resolved from hopr-bindings network definitions.
/// Expected block time is network-specific and affects indexer polling frequency.
#[derive(Clone, Debug)]
pub struct ChainConfig {
    /// Chain ID (e.g., 100 for Gnosis Chain) - read from hopr-bindings
    pub chain_id: u64,
    /// Transaction polling interval in milliseconds
    pub tx_polling_interval: u64,
    /// Network confirmation count for transaction receipts and the default indexing depth
    pub confirmations: u16,
    /// Maximum block range ceiling for adaptive RPC log queries
    pub max_block_range: u32,
    /// Successful requests spanning the full reduced log block range after which a larger range is probed again
    /// (0 = never)
    pub block_range_reprobe_interval: u32,
    /// Starting block number for channel contract (where indexing should begin)
    pub channel_contract_deploy_block: u32,
    /// Hard cap on RPC requests per second, enforced by a token bucket on the shared RPC client
    /// (None = default of 100, Some(0) = unlimited). Retries count towards the cap.
    pub max_requests_per_sec: Option<u32>,
    /// JSON-RPC error codes that the RPC client retries.
    pub retryable_json_rpc_errors: Vec<i64>,
    /// Maximum number of addresses or values in one topic position that a single `eth_getLogs` filter may carry
    /// (0 = no limit).
    pub max_logs_filter_values: usize,
    /// Maximum number of consecutive log-streaming failures before the indexer gives up.
    pub max_indexer_loop_failures: usize,
    /// Expected block time in seconds (network-specific, affects indexer polling frequency)
    pub expected_block_time: u64,
}

/// Holds addresses of all smart contracts.
#[serde_as]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ContractAddresses {
    /// wxHOPR token contract
    #[serde_as(as = "DisplayFromStr")]
    pub token: Address,
    /// Channels contract
    #[serde_as(as = "DisplayFromStr")]
    pub channels: Address,
    /// Announcements contract
    #[serde_as(as = "DisplayFromStr")]
    pub announcements: Address,
    /// Node management module contract
    #[serde_as(as = "DisplayFromStr")]
    pub module_implementation: Address,
    /// Node safe migration contract
    #[serde_as(as = "DisplayFromStr")]
    pub node_safe_migration: Address,
    /// Safe registry contract
    #[serde_as(as = "DisplayFromStr")]
    pub node_safe_registry: Address,
    /// Price oracle contract
    #[serde_as(as = "DisplayFromStr")]
    pub ticket_price_oracle: Address,
    /// Minimum ticket winning probability contract
    #[serde_as(as = "DisplayFromStr")]
    pub winning_probability_oracle: Address,
    /// Stake factory contract
    #[serde_as(as = "DisplayFromStr")]
    pub node_stake_factory: Address,
    /// xHOPR token contract
    #[serde_as(as = "DisplayFromStr")]
    #[serde(default)]
    pub xhopr_token: Address,
    /// Curvy aggregator proxy whose raw note events should be indexed. The zero address disables Curvy indexing.
    #[serde_as(as = "DisplayFromStr")]
    #[serde(default)]
    pub curvy_aggregator: Address,
    /// Curvy Vault proxy used by typed contract-read queries.
    #[serde_as(as = "DisplayFromStr")]
    #[serde(default)]
    pub curvy_vault: Address,
    /// Curvy PortalFactory used by typed portal queries.
    #[serde_as(as = "DisplayFromStr")]
    #[serde(default)]
    pub curvy_portal_factory: Address,
    /// Curvy shield router, through which a node's Safe shields with one ERC-777 `send`.
    ///
    /// Never configured: it lives at `curvy_bindings::config::shield_router_address()` on every chain, and is
    /// resolved at startup only if code is there. The zero address means it is not deployed on this network.
    #[serde_as(as = "DisplayFromStr")]
    #[serde(default)]
    pub curvy_shield_router: Address,
    /// Service registry contract.
    ///
    /// The zero address means the registry is not deployed on this network and consumers must skip the contract
    /// rather than filter logs on the null address.
    #[serde_as(as = "DisplayFromStr")]
    #[serde(default)]
    pub service_registry: Address,
}

impl ContractAddresses {
    /// Combines HOPR and Curvy deployment outputs into the runtime address set.
    pub fn new(
        hopr: &HoprContractAddresses,
        curvy_aggregator: Address,
        curvy_vault: Address,
        curvy_portal_factory: Address,
    ) -> Self {
        Self {
            token: hopr.token.to_hopr_address(),
            channels: hopr.channels.to_hopr_address(),
            announcements: hopr.announcements.to_hopr_address(),
            module_implementation: hopr.module_implementation.to_hopr_address(),
            node_safe_migration: hopr.node_safe_migration.to_hopr_address(),
            node_safe_registry: hopr.node_safe_registry.to_hopr_address(),
            ticket_price_oracle: hopr.ticket_price_oracle.to_hopr_address(),
            winning_probability_oracle: hopr.winning_probability_oracle.to_hopr_address(),
            node_stake_factory: hopr.node_stake_factory.to_hopr_address(),
            xhopr_token: hopr.xhopr_token.to_hopr_address(),
            curvy_aggregator,
            curvy_vault,
            curvy_portal_factory,
            curvy_shield_router: Address::default(),
            service_registry: hopr.service_registry.to_hopr_address(),
        }
    }
}

/// Holds instances to contracts.
#[derive(Debug)]
pub struct ContractInstances<P> {
    pub token: HoprTokenInstance<P>,
    /// xHOPR token — a distinct ERC677 token, not the wxHOPR (`token`) contract.
    pub xhopr_token: ERC677MockInstance<P>,
    pub channels: HoprChannelsInstance<P>,
    pub announcements: HoprAnnouncementsInstance<P>,
    pub module_implementation: HoprNodeManagementModuleInstance<P>,
    pub node_safe_migration: HoprNodeSafeMigrationInstance<P>,
    pub node_safe_registry: HoprNodeSafeRegistryInstance<P>,
    pub ticket_price_oracle: HoprTicketPriceOracleInstance<P>,
    pub winning_probability_oracle: HoprWinningProbabilityOracleInstance<P>,
    pub node_stake_factory: HoprNodeStakeFactoryInstance<P>,
    pub service_registry: HoprServiceRegistryInstance<P>,
}

/// Amount of xHOPR (18 decimals) minted to the deployer in the testing deployment.
///
/// Deliberately distinct from any wxHOPR amount so tests can assert xHOPR ≠ wxHOPR balances.
const XHOPR_MINT_AMOUNT: u128 = 777_000_000_000_000_000_000;

impl<P> ContractInstances<P>
where
    P: Provider + Clone,
{
    pub fn new(contract_addresses: &ContractAddresses, provider: P, _use_dummy_nr: bool) -> Self {
        Self {
            token: HoprTokenInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.token),
                provider.clone(),
            ),
            xhopr_token: ERC677MockInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.xhopr_token),
                provider.clone(),
            ),
            channels: HoprChannelsInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.channels),
                provider.clone(),
            ),
            announcements: HoprAnnouncementsInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.announcements),
                provider.clone(),
            ),
            module_implementation: HoprNodeManagementModuleInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.module_implementation),
                provider.clone(),
            ),
            node_safe_migration: HoprNodeSafeMigrationInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.node_safe_migration),
                provider.clone(),
            ),
            node_safe_registry: HoprNodeSafeRegistryInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.node_safe_registry),
                provider.clone(),
            ),
            ticket_price_oracle: HoprTicketPriceOracleInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.ticket_price_oracle),
                provider.clone(),
            ),
            winning_probability_oracle: HoprWinningProbabilityOracleInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.winning_probability_oracle),
                provider.clone(),
            ),
            node_stake_factory: HoprNodeStakeFactoryInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.node_stake_factory),
                provider.clone(),
            ),
            service_registry: HoprServiceRegistryInstance::new(
                AlloyAddress::from_hopr_address(contract_addresses.service_registry),
                provider.clone(),
            ),
        }
    }

    /// Deploys testing environment via the given provider.
    async fn inner_deploy_common_contracts_for_testing(provider: P, deployer: &ChainKeypair) -> ContractResult<Self> {
        {
            // Fund 1820 deployer and deploy ERC1820Registry
            let tx = TransactionRequest::default()
                .with_to(ERC_1820_DEPLOYER)
                .with_value(ETH_VALUE_FOR_ERC1820_DEPLOYER);

            // Sequentially executing the following transactions:
            // 1. Fund the deployer wallet
            provider.send_transaction(tx.clone()).await?.watch().await?;
            // 2. Use the fundedd deployer wallet to deploy ERC1820Registry with a signed txn
            provider
                .send_raw_transaction(&ERC_1820_REGISTRY_DEPLOY_CODE)
                .await?
                .watch()
                .await?;
        }

        // Get deployer address
        let deployer_hopr_address = deployer.public().to_address();
        let self_address = AlloyAddress::from_hopr_address(deployer_hopr_address);

        let safe_registry = HoprNodeSafeRegistry::deploy(provider.clone()).await?;
        let announcements = HoprAnnouncements::deploy(provider.clone()).await?;
        let token = HoprToken::deploy(provider.clone()).await?;

        // NOTE: `HoprNodeStakeFactory::deploy` now requires the service registry address as a
        // constructor argument, so the registry must be deployed before the stake factory. This
        // matches the order used by `DeployAll.s.sol` and `hopr-bindings`' own testing deploy.
        let service_registry = HoprServiceRegistry::deploy(
            provider.clone(),
            *token.address(),
            *safe_registry.address(),
            INIT_ADMIN_DELAY,
            self_address,
            self_address,
            INIT_TYPE_REGISTRATION_FEE,
        )
        .await?;

        let stake_factory = HoprNodeStakeFactory::deploy(
            provider.clone(),
            AlloyAddress::ZERO, // _moduleSingletonAddress - use zero for testing
            AlloyAddress::from(announcements.address().as_ref()),
            AlloyAddress::from(service_registry.address().as_ref()),
            self_address,
        )
        .await?;
        let price_oracle = HoprTicketPriceOracle::deploy(
            provider.clone(),
            self_address,
            primitives::U256::from(100000000000000000_u128), // U256::from(100000000000000000_u128),
        )
        .await?;
        let win_prob_oracle = HoprWinningProbabilityOracle::deploy(
            provider.clone(),
            self_address,
            U56::from(0xFFFFFFFFFFFFFF_u64), /* 0xFFFFFFFFFFFFFF in hex or 72057594037927935 in
                                              * decimal values */
        )
        .await?;
        // Deploy a distinct xHOPR token (ERC677) so its balance is independent of wxHOPR, and
        // seed the deployer with a recognisably different amount for balance assertions in tests.
        let xhopr_token = ERC677Mock::deploy(provider.clone()).await?;
        xhopr_token
            .batchMintInternal(vec![self_address], primitives::U256::from(XHOPR_MINT_AMOUNT))
            .send()
            .await?
            .watch()
            .await?;
        let channels = HoprChannels::deploy(
            provider.clone(),
            AlloyAddress::from(token.address().as_ref()),
            1_u32,
            AlloyAddress::from(safe_registry.address().as_ref()),
        )
        .await?;
        let module_implementation = HoprNodeManagementModule::deploy(provider.clone()).await?;
        // Note: HoprNodeSafeMigration requires Safe Singleton to be deployed, which has complex dependencies.
        // For testing purposes, we create a minimal instance with zero address that won't be used in actual tests.
        // In production, these addresses are loaded from hopr-bindings network configuration.
        let node_safe_migration = HoprNodeSafeMigrationInstance::new(AlloyAddress::ZERO, provider.clone());

        Ok(Self {
            token,
            xhopr_token,
            channels,
            announcements,
            module_implementation,
            node_safe_migration,
            node_safe_registry: safe_registry,
            ticket_price_oracle: price_oracle,
            winning_probability_oracle: win_prob_oracle,
            node_stake_factory: stake_factory,
            service_registry,
        })
    }

    /// Deploys testing environment via the given provider.
    pub async fn deploy_for_testing(provider: P, deployer: &ChainKeypair) -> ContractResult<Self> {
        let instances = Self::inner_deploy_common_contracts_for_testing(provider.clone(), deployer).await?;

        Ok(Self { ..instances })
    }

    /// Deploys testing environment via the given provider.
    pub async fn deploy_for_testing_with_staking_proxy(provider: P, deployer: &ChainKeypair) -> ContractResult<Self> {
        let instances = Self::inner_deploy_common_contracts_for_testing(provider.clone(), deployer).await?;

        Ok(Self { ..instances })
    }
}

impl<P> From<&ContractInstances<P>> for ContractAddresses
where
    P: Provider + Clone,
{
    fn from(instances: &ContractInstances<P>) -> Self {
        Self {
            token: instances.token.address().to_hopr_address(),
            channels: instances.channels.address().to_hopr_address(),
            announcements: instances.announcements.address().to_hopr_address(),
            module_implementation: instances.module_implementation.address().to_hopr_address(),
            node_safe_migration: instances.node_safe_migration.address().to_hopr_address(),
            node_safe_registry: instances.node_safe_registry.address().to_hopr_address(),
            ticket_price_oracle: instances.ticket_price_oracle.address().to_hopr_address(),
            winning_probability_oracle: instances.winning_probability_oracle.address().to_hopr_address(),
            node_stake_factory: instances.node_stake_factory.address().to_hopr_address(),
            xhopr_token: instances.xhopr_token.address().to_hopr_address(),
            curvy_aggregator: Address::default(),
            curvy_vault: Address::default(),
            curvy_portal_factory: Address::default(),
            curvy_shield_router: Address::default(),
            service_registry: instances.service_registry.address().to_hopr_address(),
        }
    }
}

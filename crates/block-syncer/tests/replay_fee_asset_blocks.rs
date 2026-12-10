//! Replays fee-asset blocks from a Fuel Core node through DA compression and checks that
//! the syncer reproduces each block ID.

use fuel_block_syncer::replay::replay_block;
use fuel_core::{
    chain_config::{
        StateConfig,
        TESTNET_WALLET_SECRETS,
    },
    combined_database::CombinedDatabase,
    service::{
        config::{
            DaCompressionConfig,
            DaCompressionMode,
        },
        Config,
        FuelService,
    },
};
use fuel_core_client::client::{
    types::TransactionStatus,
    FuelClient,
};
use fuel_core_compression::{
    decompress::decompress,
    VersionedCompressedBlock,
};
use fuel_core_compression_service::temporal_registry::{
    CompressionStorageWrapper,
    DecompressionContext,
};
use fuel_core_poa::{
    ports::BlockImporter,
    Trigger,
};
use fuel_core_storage::transactional::{
    AtomicView,
    IntoTransaction,
};
use fuel_core_types::{
    blockchain::{
        block::Block,
        consensus::{
            poa::PoAConsensus,
            Consensus,
        },
        SealedBlock,
    },
    fuel_asm::{
        op,
        RegId,
    },
    fuel_crypto::SecretKey,
    fuel_tx::{
        field::{
            MintAssetId,
            MintGasPrice,
        },
        AssetId,
        Input,
        Output,
        Transaction,
        TransactionBuilder,
    },
    fuel_types::BlockHeight,
    services::{
        block_importer::ImportResult,
        Uncommitted,
    },
};
use std::{
    str::FromStr,
    time::Duration,
};

const FUEL: AssetId = AssetId::new([42; 32]);
const RETENTION: Duration = Duration::from_secs(3600);

#[tokio::test(flavor = "multi_thread")]
async fn replays_fee_asset_blocks_from_da_with_matching_ids() {
    let secret = SecretKey::from_str(TESTNET_WALLET_SECRETS[0]).unwrap();
    let owner = Input::owner(&secret.public_key());
    let mut state = StateConfig::local_testnet();
    state.coins.truncate(4);
    for (coin, asset) in
        state
            .coins
            .iter_mut()
            .zip([AssetId::BASE, AssetId::BASE, FUEL, AssetId::BASE])
    {
        coin.owner = owner.into();
        coin.asset_id = asset;
        coin.amount = 1_000_000_000_000;
    }
    let coins = state.coins.clone();

    let mut config = Config::local_node_with_state_config(state);
    config.block_production = Trigger::Never;
    config.utxo_validation = true;
    config.txpool.utxo_validation = true;
    config.gas_price_config.starting_exec_gas_price = 1000;
    config.gas_price_config.min_exec_gas_price = 1000;
    let follower_config = config.clone();

    config.da_compression = DaCompressionMode::Enabled(DaCompressionConfig {
        retention_duration: RETENTION,
        starting_height: None,
        metrics: false,
    });
    config.block_producer.enable_fee_assets = true;
    config
        .block_producer
        .fee_asset_rates
        .insert(FUEL, 5.try_into().unwrap());
    let params = config
        .snapshot_reader
        .chain_config()
        .consensus_parameters
        .clone();
    let chain_id = params.chain_id();

    let source = FuelService::new_node(config).await.unwrap();
    let client = FuelClient::from(source.bound_address);
    let script = |coin: usize, fee_asset: bool| {
        let coin = &coins[coin];
        let mut builder =
            TransactionBuilder::script(op::ret(RegId::ONE).to_bytes().to_vec(), vec![]);
        builder
            .with_params(params.clone())
            .script_gas_limit(10_000)
            .max_fee_limit(100_000_000_000)
            .add_unsigned_coin_input(
                secret,
                coin.utxo_id(),
                coin.amount,
                coin.asset_id,
                coin.tx_pointer(),
            )
            .add_output(Output::change(owner, 0, coin.asset_id));
        if fee_asset {
            builder.fee_asset(0);
        }
        builder.finalize_as_transaction()
    };
    let produce = async |transactions: Vec<Transaction>| {
        let mut ids = vec![];
        for tx in &transactions {
            ids.push(client.submit(tx).await.unwrap());
        }
        let height = client.produce_blocks(1, None).await.unwrap();
        for id in ids {
            let status = client.transaction_status(&id).await.unwrap();
            assert!(
                matches!(status, TransactionStatus::Success { block_height, .. } if block_height == height),
                "{status:?}"
            );
        }
        height
    };

    // The first block after the producer opts in announces the FUEL price.
    let announcement = produce(vec![]).await;
    source.await_gas_price_synced().await.unwrap();
    // An explicit ETH policy in a block with only the base-asset Mint.
    let explicit_eth = produce(vec![script(0, true)]).await;
    // An ETH payment without the policy beside a FUEL payment.
    let mixed = produce(vec![script(1, false), script(2, true)]).await;
    // The next ordinary ETH block.
    let ordinary = produce(vec![script(3, false)]).await;

    let source_block = |height: BlockHeight| -> Block {
        source
            .shared
            .database
            .on_chain()
            .latest_view()
            .unwrap()
            .get_full_block(&height)
            .unwrap()
            .unwrap()
    };
    // Each Mint's asset and gas price. The node has no coinbase contract, so the Mints
    // carry no amount, but replay depends only on their order and prices.
    let mints = |height| -> Vec<(AssetId, u64)> {
        source_block(height)
            .transactions()
            .iter()
            .filter_map(Transaction::as_mint)
            .map(|mint| (*mint.mint_asset_id(), *mint.gas_price()))
            .collect()
    };
    let base_price = 1000;
    let fuel_price = 5 * base_price;
    assert_eq!(
        [announcement, explicit_eth, mixed, ordinary].map(mints),
        [
            vec![(FUEL, fuel_price), (AssetId::BASE, base_price)],
            vec![(AssetId::BASE, base_price)],
            vec![(FUEL, fuel_price), (AssetId::BASE, base_price)],
            vec![(AssetId::BASE, base_price)],
        ]
    );
    source
        .await_compression_synced_until(&ordinary)
        .await
        .unwrap();

    // The follower shares the genesis but never opts in to fee assets.
    let follower = FuelService::new_node(follower_config).await.unwrap();
    let registry = CombinedDatabase::in_memory();
    for height in [announcement, explicit_eth, mixed, ordinary] {
        let bytes = client.da_compressed_block(height).await.unwrap().unwrap();
        let compressed: VersionedCompressedBlock = postcard::from_bytes(&bytes).unwrap();
        #[cfg(feature = "fault-proving")]
        let expected_block_id = match &compressed {
            VersionedCompressedBlock::V1(block) => Some(block.header.block_id),
            _ => None,
        };
        #[cfg(not(feature = "fault-proving"))]
        let expected_block_id = None;

        let mut registry_tx = registry.compression().clone().into_transaction();
        let decompressed = decompress(
            fuel_core_compression::Config {
                temporal_registry_retention: RETENTION,
            },
            DecompressionContext {
                compression_storage: CompressionStorageWrapper {
                    storage_tx: &mut registry_tx,
                },
                onchain_db: follower.shared.database.on_chain().latest_view().unwrap(),
            },
            compressed,
        )
        .await
        .unwrap();
        registry_tx.commit().unwrap();

        let (result, changes) = replay_block(
            &follower.shared.executor,
            &chain_id,
            decompressed,
            expected_block_id,
        )
        .unwrap()
        .into();
        let replayed_id = result.block.id();
        follower
            .shared
            .block_importer
            .commit_result(Uncommitted::new(
                ImportResult::new_from_local(
                    SealedBlock {
                        entity: result.block,
                        consensus: Consensus::PoA(PoAConsensus {
                            signature: Default::default(),
                        }),
                    },
                    result.tx_status,
                    result.events,
                ),
                changes,
            ))
            .await
            .unwrap();

        assert_eq!(replayed_id, source_block(height).id(), "block {height}");
    }
}

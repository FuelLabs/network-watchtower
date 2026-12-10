//! Re-produces a block decompressed from DA with the local executor.

use anyhow::{
    anyhow,
    ensure,
};
use fuel_core::service::adapters::ExecutorAdapter;
use fuel_core_storage::transactional::Changes;
use fuel_core_types::{
    blockchain::{
        block::{
            Block,
            PartialFuelBlock,
        },
        primitives::BlockId,
    },
    fuel_tx::{
        field::{
            InputContract,
            MintAssetId,
            MintGasPrice,
        },
        Transaction,
        TxId,
        UniqueIdentifier,
    },
    fuel_types::ChainId,
    services::{
        block_producer::{
            Components,
            FeeAssetGasPrice,
        },
        executor::UncommittedResult,
    },
};
use std::collections::BTreeMap;

/// Re-produces `block` and checks that the result matches it.
///
/// `expected_block_id` is the ID recorded in the DA header, when the payload version has
/// one. Without it, the check compares every transaction ID, including the Mints.
pub fn replay_block(
    executor: &ExecutorAdapter,
    chain_id: &ChainId,
    block: PartialFuelBlock,
    expected_block_id: Option<BlockId>,
) -> anyhow::Result<UncommittedResult<Changes>> {
    let height = *block.header.height();
    let expected_tx_ids: Vec<TxId> = block
        .transactions
        .iter()
        .map(|tx| tx.id(chain_id))
        .collect();
    let components = components_from_block(block)?;
    let result = executor.produce_without_commit_from_vector(components)?;
    let execution = result.result();

    if let Some((tx_id, error)) = execution.skipped_transactions.first() {
        anyhow::bail!("Replaying block {height} skipped transaction {tx_id}: {error}");
    }
    verify_replay(
        &execution.block,
        &expected_tx_ids,
        expected_block_id,
        chain_id,
    )
    .map_err(|error| anyhow!("Replayed block {height} does not match DA: {error}"))?;

    Ok(result)
}

/// Splits the Mints off the end of a decompressed block and recovers the producer inputs
/// they record.
///
/// The base-asset Mint is last. Each non-base Mint before it records the gas price that
/// block used for its asset. They may come in any order, and an announcement Mint can
/// exist although no transaction in the block paid with its asset. This follows the
/// predefined-block path of the Fuel Core block producer.
pub fn components_from_block(
    block: PartialFuelBlock,
) -> anyhow::Result<Components<Vec<Transaction>>> {
    let PartialFuelBlock {
        header,
        mut transactions,
    } = block;
    let base_mint = transactions
        .pop()
        .and_then(|tx| tx.as_mint().cloned())
        .ok_or(anyhow!(
            "The last transaction in the block should be a mint transaction"
        ))?;

    let mut fee_asset_gas_prices = BTreeMap::new();
    while let Some(mint) = transactions.last().and_then(Transaction::as_mint) {
        let asset = *mint.mint_asset_id();
        let previous = fee_asset_gas_prices.insert(
            asset,
            FeeAssetGasPrice {
                gas_price: *mint.gas_price(),
                // The executor then emits this Mint even if no transaction paid with
                // the asset, which reproduces an announcement.
                announce: true,
            },
        );
        ensure!(
            previous.is_none(),
            "Block {} has more than one Mint for asset {asset}",
            header.height()
        );
        transactions.pop();
    }

    Ok(Components {
        header_to_produce: header,
        transactions_source: transactions,
        coinbase_recipient: base_mint.input_contract().contract_id,
        gas_price: *base_mint.gas_price(),
        fee_asset_gas_prices,
    })
}

fn verify_replay(
    produced: &Block,
    expected_tx_ids: &[TxId],
    expected_block_id: Option<BlockId>,
    chain_id: &ChainId,
) -> anyhow::Result<()> {
    let produced_tx_ids: Vec<TxId> = produced
        .transactions()
        .iter()
        .map(|tx| tx.id(chain_id))
        .collect();
    if let Some(index) = (0..produced_tx_ids.len().max(expected_tx_ids.len()))
        .find(|&i| produced_tx_ids.get(i) != expected_tx_ids.get(i))
    {
        let describe =
            |id: Option<&TxId>| id.map_or("missing".to_string(), TxId::to_string);
        anyhow::bail!(
            "transaction {index} is {} but DA has {}",
            describe(produced_tx_ids.get(index)),
            describe(expected_tx_ids.get(index))
        );
    }
    if let Some(expected) = expected_block_id {
        let id = produced.id();
        ensure!(id == expected, "block ID is {id} but DA has {expected}");
    }
    Ok(())
}

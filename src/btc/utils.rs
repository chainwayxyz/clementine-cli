// Bitcoin utility functions for Clementine CLI

use crate::btc::script::{deposit_script, recover_script};
use crate::core::config::{BridgeCliConfig, UNSPENDABLE_XONLY_PUBKEY};
use crate::core::errors::BridgeCliError;
use crate::core::secure_types::SecureKeypair;
use crate::deposit::CitreaAddress;
use crate::wallet::BitcoinAddress;
use bitcoin::consensus::{Encodable, deserialize};
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::{Secp256k1, schnorr};
use bitcoin::taproot::{LeafVersion, TaprootBuilder, TaprootSpendInfo};
use bitcoin::{
    Amount, FeeRate, OutPoint, ScriptBuf, Sequence, TapLeafHash, TapNodeHash, TapSighash,
    TapTweakHash, Transaction, TxIn, TxOut, Txid, VarInt, Weight, Witness, XOnlyPublicKey,
};
use eyre::{Context, Result};
use std::sync::LazyLock;

pub static SECP: LazyLock<Secp256k1<bitcoin::secp256k1::All>> = LazyLock::new(Secp256k1::new);

// Constants to reduce magic number duplication
pub const SATS_TO_WEI_MULTIPLIER: u64 = 10_000_000_000;

/// Convert optional BTC amount to optional Amount (reduces duplication)
pub fn convert_btc_to_amount(btc_amount: Option<f64>) -> Result<Option<Amount>, BridgeCliError> {
    match btc_amount {
        Some(btc) => Ok(Some(Amount::from_btc(btc)?)),
        None => Ok(None),
    }
}

/// Serialize a TapTree leaf in BIP-371 PSBT_OUT_TAP_TREE format
/// Format: {<8-bit depth> <8-bit leaf version> <compact size scriptlen> <script>}
fn serialize_tap_tree_leaf(depth: u8, script: &ScriptBuf) -> Vec<u8> {
    let mut buf = Vec::new();
    // 8-bit depth
    buf.push(depth);
    // 8-bit leaf version (TapScript = 0xc0)
    buf.push(LeafVersion::TapScript.to_consensus());
    // Script with compact size prefix
    let script_bytes = script.as_bytes();
    VarInt::from(script_bytes.len())
        .consensus_encode(&mut buf)
        .expect("Vec doesn't fail");
    buf.extend_from_slice(script_bytes);
    buf
}

/// Result of calculating a deposit address, including TapTree data
pub struct DepositAddressInfo {
    /// The deposit address
    pub address: BitcoinAddress,
    /// The taproot spend info
    pub spend_info: TaprootSpendInfo,
    /// PSBT_OUT_TAP_TREE serialized in BIP-371 format (hex-encoded)
    pub tap_tree_hex: String,
}

/// Calculate the deposit address and taproot spend info for a given Citrea address and recovery taproot address
pub(crate) fn calculate_deposit_address(
    citrea_address: &CitreaAddress,
    recovery_taproot_address: &BitcoinAddress,
    config: &BridgeCliConfig,
) -> Result<(BitcoinAddress, TaprootSpendInfo), BridgeCliError> {
    let result =
        calculate_deposit_address_with_tap_tree(citrea_address, recovery_taproot_address, config)?;
    Ok((result.address, result.spend_info))
}

/// Calculate the deposit address, taproot spend info, and PSBT_OUT_TAP_TREE for a given Citrea address and recovery taproot address
pub(crate) fn calculate_deposit_address_with_tap_tree(
    citrea_address: &CitreaAddress,
    recovery_taproot_address: &BitcoinAddress,
    config: &BridgeCliConfig,
) -> Result<DepositAddressInfo, BridgeCliError> {
    let deposit_script_buf = deposit_script(*citrea_address, config.aggregated_public_key);
    let recovery_key = extract_xonly_pubkey_from_address(recovery_taproot_address)?;
    let recover_script_buf = recover_script(recovery_key, config.user_takes_after);

    let taproot_spend_info = TaprootBuilder::new()
        .add_leaf(1, deposit_script_buf.clone())
        .expect("deposit script is valid")
        .add_leaf(1, recover_script_buf.clone())
        .expect("recover script is valid")
        .finalize(&SECP, *UNSPENDABLE_XONLY_PUBKEY)
        .expect("finalized script is valid");

    let deposit_address = BitcoinAddress::p2tr(
        &SECP,
        *UNSPENDABLE_XONLY_PUBKEY,
        taproot_spend_info.merkle_root(),
        config.network,
    );

    // Serialize PSBT_OUT_TAP_TREE in BIP-371 format
    // Both leaves are at depth 1 in DFS order (deposit_script first, then recover_script)
    let mut tap_tree_bytes = Vec::new();
    tap_tree_bytes.extend(serialize_tap_tree_leaf(1, &deposit_script_buf));
    tap_tree_bytes.extend(serialize_tap_tree_leaf(1, &recover_script_buf));

    Ok(DepositAddressInfo {
        address: deposit_address,
        spend_info: taproot_spend_info,
        tap_tree_hex: hex::encode(tap_tree_bytes),
    })
}

fn sign_with_tweak(
    keypair: &SecureKeypair,
    sighash: TapSighash,
    merkle_root: Option<TapNodeHash>,
) -> schnorr::Signature {
    use bitcoin::hashes::Hash;
    SECP.sign_schnorr_no_aux_rand(
        &bitcoin::secp256k1::Message::from_digest(*sighash.as_byte_array()),
        &keypair
            .as_ref()
            .add_xonly_tweak(
                &SECP,
                &TapTweakHash::from_key_and_tweak(
                    keypair.as_ref().x_only_public_key().0,
                    merkle_root,
                )
                .to_scalar(),
            )
            .unwrap(),
    )
}

#[allow(clippy::too_many_arguments)]
/// Sign a recovery transaction with a given keypair, Citrea address, recovery taproot address, deposit outpoint, deposit amount, destination address, fee rate, and network
pub(crate) fn sign_recovery_tx(
    keypair: &SecureKeypair,
    citrea_address: &CitreaAddress,
    recovery_taproot_address: &BitcoinAddress,
    deposit_outpoint: &OutPoint,
    deposit_amount: Amount,
    destination_address: &BitcoinAddress,
    fee_rate: FeeRate,
    config: &BridgeCliConfig,
) -> Result<Transaction, BridgeCliError> {
    let (deposit_address, taproot_spend_info) =
        calculate_deposit_address(citrea_address, recovery_taproot_address, config)?;

    let recovery_script =
        create_recovery_script_for_address(recovery_taproot_address, config.user_takes_after)?;

    let sequence_height = u16::try_from(config.user_takes_after).map_err(|e| {
        tracing::error!(
            "user_takes_after: {} exceeds CSV limit: {}",
            config.user_takes_after,
            e
        );
        BridgeCliError::Eyre(eyre::eyre!(
            "user_takes_after exceeds CSV limit of 65535 blocks"
        ))
    })?;

    let txin = TxIn {
        previous_output: *deposit_outpoint,
        script_sig: ScriptBuf::default(),
        sequence: Sequence::from_height(sequence_height),
        witness: Witness::default(),
    };

    let prevout = TxOut {
        value: deposit_amount,
        script_pubkey: deposit_address.script_pubkey(),
    };

    let txout = TxOut {
        value: deposit_amount,
        script_pubkey: destination_address.script_pubkey(),
    };

    let mut recovery_tx = Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![txin],
        output: vec![txout],
    };

    // This is the weight of the transaction without script_pubkey.
    let mut weight = Weight::from_wu(414);
    let destination_address_script_len = destination_address.script_pubkey().to_bytes().len();
    weight += Weight::from_wu(destination_address_script_len as u64 * 4);
    let fee = fee_rate
        .fee_wu(weight)
        .ok_or_else(|| eyre::eyre!("Recovery fee overflows at this transaction weight"))?;
    let output_amount: Amount = match deposit_amount.checked_sub(fee) {
        Some(amt) => amt,
        None => return Err(eyre::eyre!("Insufficient funds for fee").into()),
    };
    if output_amount < Amount::from_sat(546) {
        return Err(eyre::eyre!("Output amount below dust threshold").into());
    }
    recovery_tx.output[0].value = output_amount;

    let mut sighash_cache = bitcoin::sighash::SighashCache::new(recovery_tx.clone());

    let sighash = sighash_cache
        .taproot_script_spend_signature_hash(
            0,
            &bitcoin::sighash::Prevouts::All(&[prevout]),
            TapLeafHash::from_script(&recovery_script, LeafVersion::TapScript),
            bitcoin::TapSighashType::Default,
        )
        .unwrap();

    tracing::debug!("sighash: {:?}", sighash);
    tracing::debug!("recovery_script: {:?}", recovery_script);
    tracing::debug!(
        "recovery key: {:?}",
        extract_xonly_pubkey_from_address(recovery_taproot_address)
    );
    tracing::debug!("input_amount: {:?}", deposit_amount);

    let sig = sign_with_tweak(keypair, sighash, None);

    let taproot_signature = bitcoin::taproot::Signature {
        signature: sig,
        sighash_type: bitcoin::TapSighashType::Default,
    };

    let spend_control_block = taproot_spend_info
        .control_block(&(recovery_script.clone(), LeafVersion::TapScript))
        .unwrap();

    let mut witness = bitcoin::Witness::new();
    witness.push(taproot_signature.serialize());
    witness.push(recovery_script.as_script());
    witness.push(spend_control_block.serialize());

    recovery_tx.input[0].witness = witness;

    tracing::debug!(
        "recovery_tx: {:?}",
        hex::encode(bitcoin::consensus::serialize(&recovery_tx))
    );
    let weight = recovery_tx.weight();
    tracing::debug!("weight: {:?}", weight);

    Ok(recovery_tx)
}

pub(crate) fn verify_recovery_tx(
    recovery_tx: &Transaction,
    citrea_address: &CitreaAddress,
    recovery_taproot_address: &BitcoinAddress,
    input_amount: Option<Amount>,
    config: &BridgeCliConfig,
) -> Result<(Txid, BitcoinAddress, Amount), BridgeCliError> {
    // sanity check input count
    if recovery_tx.input.len() != 1 {
        return Err(eyre::eyre!("Recovery transaction must have exactly one input").into());
    }

    // sanity check output count
    if recovery_tx.output.len() != 1 {
        return Err(eyre::eyre!("Recovery transaction must have exactly one output").into());
    }

    // sanity check that the input has a witness
    if recovery_tx.input[0].witness.is_empty() {
        return Err(eyre::eyre!("Recovery transaction input must have a witness").into());
    }

    // sanity check that the witness has 3 items
    if recovery_tx.input[0].witness.len() != 3 {
        return Err(
            eyre::eyre!("Recovery transaction input witness must have exactly 3 items").into(),
        );
    }
    tracing::debug!("Calculating deposit address and taproot spend info");
    let (deposit_address, taproot_spend_info) =
        calculate_deposit_address(citrea_address, recovery_taproot_address, config)?;

    let recovery_script =
        create_recovery_script_for_address(recovery_taproot_address, config.user_takes_after)?;
    let recovery_key = extract_xonly_pubkey_from_address(recovery_taproot_address)?;

    // 1. check that the second element of the witness is the recovery script
    if recovery_tx.input[0].witness[1] != recovery_script.as_script().to_bytes() {
        return Err(eyre::eyre!(
            "Recovery transaction input witness second element is not the correct recovery script, may be a different recovery script"
        ).into());
    }

    // 2. check that the third element of the witness is the spend control block
    if recovery_tx.input[0].witness[2]
        != taproot_spend_info
            .control_block(&(recovery_script.clone(), LeafVersion::TapScript))
            .unwrap()
            .serialize()
    {
        return Err(eyre::eyre!(
            "Recovery transaction input witness third element is not the correct spend control block, may be a different spend control block"
        ).into());
    }

    let taproot_signature =
        bitcoin::taproot::Signature::from_slice(&recovery_tx.input[0].witness[0]).wrap_err(
            "Recovery transaction input witness first element is not a valid taproot signature",
        )?;

    let sighash_type =
        if taproot_signature.sighash_type == bitcoin::TapSighashType::SinglePlusAnyoneCanPay {
            bitcoin::TapSighashType::SinglePlusAnyoneCanPay
        } else if taproot_signature.sighash_type == bitcoin::TapSighashType::Default
            || taproot_signature.sighash_type == bitcoin::TapSighashType::All
        {
            bitcoin::TapSighashType::Default
        } else {
            return Err(eyre::eyre!("Signature type not supported").into());
        };

    let input_amount = input_amount.unwrap_or(config.bridge_amount);

    let prevout = TxOut {
        value: input_amount,
        script_pubkey: deposit_address.script_pubkey(),
    };

    let mut sighash_cache = bitcoin::sighash::SighashCache::new(recovery_tx.clone());

    let sighash = if sighash_type == bitcoin::TapSighashType::SinglePlusAnyoneCanPay {
        sighash_cache
            .taproot_script_spend_signature_hash(
                0,
                &bitcoin::sighash::Prevouts::One(0, &prevout),
                TapLeafHash::from_script(&recovery_script, LeafVersion::TapScript),
                bitcoin::TapSighashType::SinglePlusAnyoneCanPay,
            )
            .unwrap()
    } else {
        sighash_cache
            .taproot_script_spend_signature_hash(
                0,
                &bitcoin::sighash::Prevouts::All(&[prevout]),
                TapLeafHash::from_script(&recovery_script, LeafVersion::TapScript),
                bitcoin::TapSighashType::Default,
            )
            .unwrap()
    };

    tracing::debug!("sighash: {:?}", sighash);
    tracing::debug!("taproot_signature: {:?}", taproot_signature);
    tracing::debug!("recovery_key: {:?}", recovery_key);
    tracing::debug!("input_amount: {:?}", input_amount);

    // verify the signature
    SECP.verify_schnorr(
        &taproot_signature.signature,
        &bitcoin::secp256k1::Message::from_digest(*sighash.as_byte_array()),
        &recovery_key,
    )
    .wrap_err(
        "Signature verification failed. Possible causes include an incorrect input amount, an invalid signature, or a mismatched public key."
    )?;

    let output_address = BitcoinAddress::from_script(
        &recovery_tx.output[0].script_pubkey,
        config.network,
    )
    .wrap_err(
        "Recovery transaction output script pubkey is not a valid address, may be a different address"
    )?;

    Ok((
        recovery_tx.input[0].previous_output.txid,
        output_address,
        recovery_tx.output[0].value,
    ))
}

pub(crate) fn sign_withdrawal_signature(
    keypair: &SecureKeypair,
    signer_address: &BitcoinAddress,
    withdrawal_utxo: &OutPoint,
    destination_address: &BitcoinAddress,
    amount: Amount,
    config: &BridgeCliConfig,
) -> Result<bitcoin::taproot::Signature, BridgeCliError> {
    let withdrawal_tx = create_withdrawal_transaction(withdrawal_utxo, destination_address, amount);
    let prevout = create_withdrawal_prevout(signer_address, config);

    let sighash = create_withdrawal_sighash(&withdrawal_tx, &prevout)?;
    let sig = sign_with_tweak(keypair, sighash, None);

    Ok(bitcoin::taproot::Signature {
        signature: sig,
        sighash_type: bitcoin::TapSighashType::SinglePlusAnyoneCanPay,
    })
}

fn create_withdrawal_transaction(
    withdrawal_utxo: &OutPoint,
    destination_address: &BitcoinAddress,
    amount: Amount,
) -> Transaction {
    let txin = TxIn {
        previous_output: *withdrawal_utxo,
        script_sig: ScriptBuf::default(),
        sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
        witness: Witness::default(),
    };

    let txout = TxOut {
        value: amount,
        script_pubkey: destination_address.script_pubkey(),
    };

    Transaction {
        version: bitcoin::transaction::Version::non_standard(3),
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![txin],
        output: vec![txout],
    }
}

pub(crate) fn verify_withdrawal_signature(
    sig: &bitcoin::taproot::Signature,
    signer_address: &BitcoinAddress,
    withdrawal_utxo: &OutPoint,
    destination_address: &BitcoinAddress,
    amount: Amount,
    config: &BridgeCliConfig,
) -> Result<(), BridgeCliError> {
    let withdrawal_tx = create_withdrawal_transaction(withdrawal_utxo, destination_address, amount);
    let prevout = create_withdrawal_prevout(signer_address, config);

    let sighash = create_withdrawal_sighash(&withdrawal_tx, &prevout)?;

    SECP.verify_schnorr(
        &sig.signature,
        &bitcoin::secp256k1::Message::from_digest(*sighash.as_byte_array()),
        &extract_xonly_pubkey_from_address(signer_address)?,
    )
    .wrap_err("Signature verification failed")?;

    Ok(())
}

/// Create a sighash for withdrawal transactions (reduces duplication)
fn create_withdrawal_sighash(
    withdrawal_tx: &Transaction,
    prevout: &TxOut,
) -> Result<TapSighash, BridgeCliError> {
    let mut sighash_cache = bitcoin::sighash::SighashCache::new(withdrawal_tx.clone());
    Ok(sighash_cache
        .taproot_key_spend_signature_hash(
            0,
            &bitcoin::sighash::Prevouts::One(0, prevout),
            bitcoin::TapSighashType::SinglePlusAnyoneCanPay,
        )
        .unwrap())
}

/// Create prevout for withdrawal transactions (reduces duplication)
fn create_withdrawal_prevout(signer_address: &BitcoinAddress, config: &BridgeCliConfig) -> TxOut {
    TxOut {
        value: config.dust_utxo_amount,
        script_pubkey: signer_address.script_pubkey(),
    }
}

/// Extract XOnly public key from taproot address (reduces duplication)
fn extract_xonly_pubkey_from_address(
    address: &BitcoinAddress,
) -> Result<XOnlyPublicKey, BridgeCliError> {
    if address.address_type() != Some(bitcoin::AddressType::P2tr) {
        return Err(BridgeCliError::NotTaprootAddress(address.to_string()));
    }

    let script_bytes = address.script_pubkey().to_bytes();
    if script_bytes.len() < 34 {
        return Err(BridgeCliError::InvalidAddressFormat(address.to_string()));
    }

    XOnlyPublicKey::from_slice(&script_bytes[2..34]).map_err(|e| {
        tracing::error!("Failed to extract XOnly public key: {}", e);
        eyre::eyre!("Failed to extract XOnly public key").into()
    })
}

/// Create recovery script from taproot address (reduces duplication)
fn create_recovery_script_for_address(
    recovery_taproot_address: &BitcoinAddress,
    user_takes_after: u64,
) -> Result<ScriptBuf, BridgeCliError> {
    let recovery_key = extract_xonly_pubkey_from_address(recovery_taproot_address)?;
    Ok(recover_script(recovery_key, user_takes_after))
}

/// Parse a transaction from its hexadecimal representation
pub fn parse_transaction_hex(tx_hex: &str) -> Result<bitcoin::Transaction, BridgeCliError> {
    let tx_bytes = hex::decode(tx_hex).map_err(|e| BridgeCliError::HexDecodeError {
        source: e,
        hex_string: tx_hex.to_string(),
    })?;
    let transaction: bitcoin::Transaction =
        deserialize(&tx_bytes).map_err(|e| BridgeCliError::TransactionDeserializeError {
            source: e,
            tx_hex: tx_hex.to_string(),
        })?;
    Ok(transaction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::address::calculate_taproot_address;
    use bitcoin::Network;
    use bitcoin::address::AddressType;
    use bitcoin::key::Keypair;
    use bitcoin::secp256k1::SecretKey;

    #[test]
    fn test_calculate_taproot_address() {
        let secret_key = SecretKey::from_slice(&[1u8; 32]).unwrap();
        let keypair = Keypair::from_secret_key(&SECP, &secret_key);
        let secure_keypair = SecureKeypair::new(keypair);
        let address = calculate_taproot_address(&secure_keypair, Network::Testnet4);
        assert_eq!(address.address_type(), Some(AddressType::P2tr));
    }

    #[test]
    fn test_deposit_amount_hex() {
        let deposit_amount_u64: u64 = 10_000_000_000_000_000_000;
        let deposit_amount_hex = format!("0x{:X}", deposit_amount_u64);
        assert_eq!(deposit_amount_hex, "0x8AC7230489E80000");
    }

    fn create_test_config() -> BridgeCliConfig {
        use crate::core::config::{BridgeCliConfig, NetworkConfigs};

        // Use default regtest config from NetworkConfigs
        let network_configs = NetworkConfigs {
            bitcoin: BridgeCliConfig::default(),
            testnet4: BridgeCliConfig::default(),
            signet: Some(BridgeCliConfig::default()),
            regtest: Some(BridgeCliConfig {
                network: Network::Regtest,
                aggregated_public_key: *crate::core::config::UNSPENDABLE_XONLY_PUBKEY,
                esplora_rest_api: Some(reqwest::Url::parse("http://localhost:3006").unwrap()),
                citrea_chain_id: 5115,
                citrea_rpc_url: Some(reqwest::Url::parse("http://localhost:8545").unwrap()),
                citrea_backend_endpoint: reqwest::Url::parse("http://localhost:8080").unwrap(),
                withdrawal_sign_url: reqwest::Url::parse("http://127.0.0.1:12345/").unwrap(),
                user_takes_after: 4320,
                bridge_amount: Amount::from_sat(100000),
                optimistic_withdrawal_amount: Amount::from_sat(50000),
                operator_withdrawal_amount: Amount::from_sat(1000),
                dust_utxo_amount: Amount::from_sat(330),
                bridge_contract_address: "0x1234567890123456789012345678901234567890".to_string(),
                bitcoin_config: None,
                move_tx_finalization_blocks: 5,
            }),
        };
        network_configs.regtest.unwrap()
    }

    fn create_test_keypair() -> SecureKeypair {
        let secret_key = SecretKey::from_slice(&[1u8; 32]).unwrap();
        let keypair = Keypair::from_secret_key(&SECP, &secret_key);
        SecureKeypair::new(keypair)
    }

    fn create_test_outpoint() -> OutPoint {
        use bitcoin::Txid;
        OutPoint {
            txid: Txid::from_byte_array([1u8; 32]),
            vout: 0,
        }
    }

    struct TestSetup {
        config: BridgeCliConfig,
        recovery_keypair: SecureKeypair,
        recovery_address: BitcoinAddress,
        citrea_address: CitreaAddress,
        deposit_outpoint: OutPoint,
        deposit_amount: Amount,
    }

    impl TestSetup {
        fn new() -> Self {
            let config = create_test_config();
            let recovery_keypair = create_test_keypair();
            let recovery_address = calculate_taproot_address(&recovery_keypair, config.network);
            let citrea_address = CitreaAddress::from([0u8; 20]);
            let deposit_outpoint = create_test_outpoint();
            let deposit_amount = Amount::from_sat(100000);

            Self {
                config,
                recovery_keypair,
                recovery_address,
                citrea_address,
                deposit_outpoint,
                deposit_amount,
            }
        }
    }

    fn create_destination_address(
        address_type: AddressType,
        network: Network,
        key_offset: u8,
    ) -> BitcoinAddress {
        use bitcoin::key::{CompressedPublicKey, PublicKey};
        use bitcoin::script::Builder;

        let destination_secret = SecretKey::from_slice(&[key_offset; 32]).unwrap();
        let destination_keypair = Keypair::from_secret_key(&SECP, &destination_secret);
        let destination_pubkey = PublicKey::from(destination_keypair.public_key());
        let destination_compressed_pubkey =
            CompressedPublicKey::try_from(destination_pubkey).unwrap();

        match address_type {
            AddressType::P2tr => {
                let secure_keypair = SecureKeypair::new(destination_keypair);
                calculate_taproot_address(&secure_keypair, network)
            }
            AddressType::P2wpkh => BitcoinAddress::p2wpkh(&destination_compressed_pubkey, network),
            AddressType::P2pkh => BitcoinAddress::p2pkh(destination_compressed_pubkey, network),
            AddressType::P2sh => {
                let destination_redeem_script = Builder::new()
                    .push_int(0)
                    .push_slice(destination_compressed_pubkey.pubkey_hash())
                    .into_script();
                BitcoinAddress::p2sh(&destination_redeem_script, network).unwrap()
            }
            AddressType::P2wsh => {
                let witness_script = Builder::new()
                    .push_slice(destination_compressed_pubkey.to_bytes())
                    .push_opcode(bitcoin::opcodes::all::OP_CHECKSIG)
                    .into_script();
                BitcoinAddress::p2wsh(&witness_script, network)
            }
            _ => panic!("Unsupported address type"),
        }
    }

    fn get_test_fee_rates() -> [FeeRate; 4] {
        [
            FeeRate::from_sat_per_vb(1).unwrap(),
            FeeRate::from_sat_per_vb(10).unwrap(),
            FeeRate::from_sat_per_vb(50).unwrap(),
            FeeRate::from_sat_per_vb(100).unwrap(),
        ]
    }

    fn assert_fee_rate_correctness(
        signed_tx: &Transaction,
        fee_rate: FeeRate,
        deposit_amount: Amount,
    ) {
        assert_eq!(
            signed_tx.input.len(),
            1,
            "Transaction must have exactly one input"
        );
        assert_eq!(
            signed_tx.output.len(),
            1,
            "Transaction must have exactly one output"
        );

        let actual_weight = signed_tx.weight();
        let expected_fee = fee_rate.fee_wu(actual_weight).unwrap();
        let expected_output_amount = deposit_amount.checked_sub(expected_fee).unwrap();

        assert_eq!(
            signed_tx.output[0].value, expected_output_amount,
            "Output amount should account for fees correctly"
        );

        let actual_fee = deposit_amount - signed_tx.output[0].value;
        assert_eq!(
            actual_fee, expected_fee,
            "Fee calculation should be correct"
        );

        assert!(
            signed_tx.output[0].value >= Amount::from_sat(546),
            "Output should be above dust threshold"
        );
    }

    #[test]
    fn test_parse_transaction_hex_roundtrip() {
        let config = create_test_config();
        let outpoint = create_test_outpoint();
        let destination_address =
            create_destination_address(AddressType::P2wpkh, config.network, 7);
        let tx = create_withdrawal_transaction(
            &outpoint,
            &destination_address,
            Amount::from_sat(50_000),
        );

        let tx_hex = hex::encode(bitcoin::consensus::serialize(&tx));
        let parsed = parse_transaction_hex(&tx_hex).expect("parse");

        assert_eq!(parsed, tx);
    }

    #[test]
    fn test_parse_transaction_hex_rejects_invalid_hex() {
        let err = parse_transaction_hex("not-hex").expect_err("invalid hex");
        assert!(matches!(err, BridgeCliError::HexDecodeError { .. }));
    }

    #[test]
    fn test_extract_xonly_pubkey_from_address_requires_taproot() {
        let config = create_test_config();
        let address = create_destination_address(AddressType::P2wpkh, config.network, 8);
        let err = extract_xonly_pubkey_from_address(&address).expect_err("not taproot");
        assert!(matches!(err, BridgeCliError::NotTaprootAddress(_)));
    }

    #[test]
    fn test_withdrawal_signature_round_trip() {
        let config = create_test_config();
        let keypair = create_test_keypair();
        let signer_address = calculate_taproot_address(&keypair, config.network);
        let destination_address =
            create_destination_address(AddressType::P2wpkh, config.network, 9);
        let outpoint = create_test_outpoint();
        let amount = Amount::from_sat(42_000);

        let sig = sign_withdrawal_signature(
            &keypair,
            &signer_address,
            &outpoint,
            &destination_address,
            amount,
            &config,
        )
        .expect("sign");

        verify_withdrawal_signature(
            &sig,
            &signer_address,
            &outpoint,
            &destination_address,
            amount,
            &config,
        )
        .expect("verify");
    }

    #[test]
    fn test_withdrawal_signature_rejects_modified_amount() {
        let config = create_test_config();
        let keypair = create_test_keypair();
        let signer_address = calculate_taproot_address(&keypair, config.network);
        let destination_address =
            create_destination_address(AddressType::P2wpkh, config.network, 10);
        let outpoint = create_test_outpoint();
        let amount = Amount::from_sat(42_000);

        let sig = sign_withdrawal_signature(
            &keypair,
            &signer_address,
            &outpoint,
            &destination_address,
            amount,
            &config,
        )
        .expect("sign");

        let tampered_amount = Amount::from_sat(amount.to_sat() + 1);
        assert!(
            verify_withdrawal_signature(
                &sig,
                &signer_address,
                &outpoint,
                &destination_address,
                tampered_amount,
                &config,
            )
            .is_err()
        );
    }

    #[test]
    fn test_verify_recovery_tx_round_trip() {
        let setup = TestSetup::new();
        let destination_address =
            create_destination_address(AddressType::P2wpkh, setup.config.network, 11);

        let signed_tx = sign_recovery_tx(
            &setup.recovery_keypair,
            &setup.citrea_address,
            &setup.recovery_address,
            &setup.deposit_outpoint,
            setup.deposit_amount,
            &destination_address,
            FeeRate::from_sat_per_vb(10).unwrap(),
            &setup.config,
        )
        .expect("sign recovery tx");

        let (txid, output_address, output_amount) = verify_recovery_tx(
            &signed_tx,
            &setup.citrea_address,
            &setup.recovery_address,
            Some(setup.deposit_amount),
            &setup.config,
        )
        .expect("verify recovery tx");

        assert_eq!(txid, setup.deposit_outpoint.txid);
        assert_eq!(output_address, destination_address);
        assert_eq!(output_amount, signed_tx.output[0].value);
    }

    #[test]
    fn test_verify_recovery_tx_rejects_wrong_witness_count() {
        let setup = TestSetup::new();
        let destination_address =
            create_destination_address(AddressType::P2wpkh, setup.config.network, 12);

        let mut signed_tx = sign_recovery_tx(
            &setup.recovery_keypair,
            &setup.citrea_address,
            &setup.recovery_address,
            &setup.deposit_outpoint,
            setup.deposit_amount,
            &destination_address,
            FeeRate::from_sat_per_vb(10).unwrap(),
            &setup.config,
        )
        .expect("sign recovery tx");

        let mut witness_items = signed_tx.input[0].witness.to_vec();
        witness_items.pop();
        signed_tx.input[0].witness = Witness::from_slice(&witness_items);

        let err = verify_recovery_tx(
            &signed_tx,
            &setup.citrea_address,
            &setup.recovery_address,
            Some(setup.deposit_amount),
            &setup.config,
        )
        .expect_err("invalid witness count");

        assert!(
            err.to_string()
                .contains("Recovery transaction input witness must have exactly 3 items")
        );
    }

    #[test]
    fn sign_recovery_tx_rejects_fee_overflow() {
        let setup = TestSetup::new();
        let err = sign_recovery_tx(
            &setup.recovery_keypair,
            &setup.citrea_address,
            &setup.recovery_address,
            &setup.deposit_outpoint,
            setup.deposit_amount,
            &setup.recovery_address,
            FeeRate::MAX,
            &setup.config,
        )
        .expect_err("overflowing recovery fee");
        assert!(err.to_string().contains("Recovery fee overflows"));
    }

    fn test_fee_rate_correctness_for_address_type(address_type: AddressType, key_offset: u8) {
        let setup = TestSetup::new();
        let destination_address =
            create_destination_address(address_type, setup.config.network, key_offset);

        for fee_rate in get_test_fee_rates() {
            let result = sign_recovery_tx(
                &setup.recovery_keypair,
                &setup.citrea_address,
                &setup.recovery_address,
                &setup.deposit_outpoint,
                setup.deposit_amount,
                &destination_address,
                fee_rate,
                &setup.config,
            );

            assert!(
                result.is_ok(),
                "Failed to sign recovery tx with fee rate {:?} for address type",
                fee_rate
            );

            let signed_tx = result.unwrap();
            assert_fee_rate_correctness(&signed_tx, fee_rate, setup.deposit_amount);
        }
    }

    #[test]
    fn test_sign_recovery_tx_p2tr_fee_rate_correctness() {
        test_fee_rate_correctness_for_address_type(AddressType::P2tr, 2);
    }

    #[test]
    fn test_sign_recovery_tx_p2wpkh_fee_rate_correctness() {
        test_fee_rate_correctness_for_address_type(AddressType::P2wpkh, 3);
    }

    #[test]
    fn test_sign_recovery_tx_p2pkh_fee_rate_correctness() {
        test_fee_rate_correctness_for_address_type(AddressType::P2pkh, 4);
    }

    #[test]
    fn test_sign_recovery_tx_p2sh_fee_rate_correctness() {
        test_fee_rate_correctness_for_address_type(AddressType::P2sh, 5);
    }

    #[test]
    fn test_sign_recovery_tx_p2wsh_fee_rate_correctness() {
        test_fee_rate_correctness_for_address_type(AddressType::P2wsh, 6);
    }

    #[test]
    fn test_serialize_tap_tree_leaf_format() {
        // Create a simple script
        let script = ScriptBuf::from_hex("51").unwrap(); // OP_TRUE
        let serialized = serialize_tap_tree_leaf(1, &script);

        // Expected format: [depth=1][version=0xc0][varInt=1][script=51]
        assert_eq!(serialized.len(), 4);
        assert_eq!(serialized[0], 1); // depth
        assert_eq!(serialized[1], 0xc0); // TapScript leaf version
        assert_eq!(serialized[2], 1); // compact size (script length = 1)
        assert_eq!(serialized[3], 0x51); // script byte (OP_TRUE)
    }

    #[test]
    fn test_calculate_deposit_address_with_tap_tree_returns_valid_hex() {
        let config = create_test_config();
        let keypair = create_test_keypair();
        let recovery_address = calculate_taproot_address(&keypair, config.network);
        let citrea_address = CitreaAddress::from([0u8; 20]);

        let result =
            calculate_deposit_address_with_tap_tree(&citrea_address, &recovery_address, &config)
                .expect("should calculate deposit address");

        // Verify the tap_tree_hex is valid hex
        let tap_tree_bytes = hex::decode(&result.tap_tree_hex).expect("should be valid hex");

        // The serialization should contain two leaves at depth 1
        // Each leaf starts with depth (1 byte) + version (1 byte) + varInt length + script
        assert!(!tap_tree_bytes.is_empty());

        // First leaf should start with depth=1, version=0xc0
        assert_eq!(tap_tree_bytes[0], 1); // depth of first leaf
        assert_eq!(tap_tree_bytes[1], 0xc0); // TapScript version

        // Verify the address matches
        let (simple_address, _) =
            calculate_deposit_address(&citrea_address, &recovery_address, &config)
                .expect("should calculate deposit address");
        assert_eq!(result.address, simple_address);
    }
}

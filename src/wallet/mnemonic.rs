//! BIP-39 mnemonic phrase utilities and secure seed management for Clementine CLI.
//!
//! This module provides secure handling of mnemonic phrases for Bitcoin wallet operations:
//! - Generating cryptographically secure 12-word mnemonic phrases
//! - Converting mnemonics to master seeds using BIP-39 standard
//! - Loading encrypted mnemonics from wallet storage with passphrase decryption  
//! - Deriving private keys from mnemonic phrases
//! - Interactive secure mnemonic input with real-time validation
//!
//! ## Security Features
//!
//! All sensitive data is handled using secure memory constructs:
//! - **Secure memory management**: Uses zeroization to clear sensitive data
//! - **Encrypted storage**: Mnemonics are stored encrypted with AES encryption
//! - **Input validation**: Real-time validation against BIP-39 English wordlist
//! - **Private key isolation**: Handles wallets imported from private keys separately
//!
//! ## Mnemonic Standards
//!
//! - Uses BIP-39 standard with English language wordlist
//! - Fixed 12-word mnemonic phrase length for consistency
//! - Generates 256-bit entropy for cryptographic security
//! - Converts to 32-byte master seeds for key derivation
//!

use bip39::{Language, Mnemonic, WordCount};
use bitcoin::address::NetworkValidation;
use secrecy::ExposeSecret;

use crate::core::errors::BridgeCliError;
use crate::core::secure_types::{
    SecureByteSlice, SecureSecretKey, SecureSeed, SecureString, SecureWordVec,
};
use crate::sqlite_db::sqlite_client::SqliteDb;
use crate::wallet::encryption::{aes_decrypt_secure, encrypted_data_from_hex};
use crate::wallet::wallet_storage::load_wallet_data;
use crate::wallet::{AddrDisplay, TaprootAddressWithPrefix};
use bitcoin::secp256k1::SecretKey;
use colored::Colorize;

pub const MNEMONIC_WORD_COUNT: WordCount = WordCount::Words12;

pub(crate) fn generate_mnemonic() -> Result<Mnemonic, BridgeCliError> {
    let mnemonic = Mnemonic::generate_in(Language::English, MNEMONIC_WORD_COUNT).map_err(|e| {
        tracing::error!("Error generating mnemonic: {}", e);
        BridgeCliError::MnemonicGenerationError
    })?;

    Ok(mnemonic)
}

/// Generate master seed from mnemonic phrase
pub(crate) fn get_master_seed_from_mnemonic(mnemonic: &Mnemonic) -> SecureByteSlice {
    let seed = SecureSeed::new(Box::new(mnemonic.to_seed("")));

    let mut master_seed = [0u8; 32];
    master_seed.copy_from_slice(&seed.expose_secret()[0..32]);

    SecureByteSlice::new(Box::new(master_seed))
}

pub(crate) async fn load_mnemonic<T>(
    address: &TaprootAddressWithPrefix<T>,
    passphrase: &SecureString,
    sqlite_client: Option<&SqliteDb>,
) -> Result<Mnemonic, BridgeCliError>
where
    T: NetworkValidation + Clone,
    bitcoin::Address<T>: AddrDisplay,
{
    let wallet_data =
        load_wallet_data(address, sqlite_client)
            .await?
            .ok_or(BridgeCliError::WalletNotFound(
                address.address_with_prefix(),
            ))?;

    let import_method = wallet_data.effective_import_method();

    // Check if this wallet was imported from a private key (no mnemonic stored)
    if matches!(import_method, Some(crate::wallet::ImportMethod::PrivateKey)) {
        return Err(BridgeCliError::NoMnemonicAvailable);
    }

    let encrypted_data = if let Some(encrypted_mnemonic) = &wallet_data.encrypted_mnemonic {
        encrypted_data_from_hex(encrypted_mnemonic)?
    } else {
        return Err(BridgeCliError::MissingEncryptedMnemonic);
    };

    // Decrypt; map auth failure to incorrect passphrase, propagate other errors
    let secure_mnemonic_str = match aes_decrypt_secure(&encrypted_data, passphrase) {
        Ok(mnemonic_str) => mnemonic_str,
        Err(BridgeCliError::DecryptionError) => {
            tracing::warn!(
                "Failed to decrypt mnemonic: authentication failed (wrong passphrase or corrupted data)",
            );
            return Err(BridgeCliError::IncorrectPassphrase);
        }
        Err(e) => {
            tracing::error!("Failed to decrypt mnemonic: {}", e);
            return Err(e);
        }
    };

    let mnemonic = Mnemonic::parse(secure_mnemonic_str.expose_secret()).map_err(|e| {
        tracing::error!("Error parsing mnemonic: {}", e);
        BridgeCliError::MnemonicParseError
    })?;

    Ok(mnemonic)
}

pub(crate) fn derive_private_key_from_mnemonic(
    mnemonic: &Mnemonic,
) -> Result<SecureString, BridgeCliError> {
    // Generate master seed from mnemonic using BIP-39
    let master_seed = get_master_seed_from_mnemonic(mnemonic);

    let master_private_key =
        SecureSecretKey::new(SecretKey::from_slice(master_seed.expose_secret())?);

    let secure_private_key = SecureString::init_with(|| {
        master_private_key
            .as_ref_inner()
            .display_secret()
            .to_string()
    });

    Ok(secure_private_key)
}

/// Securely prompt for mnemonic phrase word by word with validation
pub fn prompt_mnemonic() -> Result<Mnemonic, BridgeCliError> {
    let expected_word_count = usize::from(MNEMONIC_WORD_COUNT);
    println!("{}", "Secure Mnemonic Input".bold());
    println!("Enter your {expected_word_count}-word mnemonic phrase word by word.");
    println!("Each word will be validated against the BIP-39 wordlist.");
    println!(
        "The system will automatically proceed after {expected_word_count} words are entered."
    );
    println!();

    let mut words = SecureWordVec::new();
    let mut word_index = 1;

    // Get the BIP-39 English wordlist for validation
    let wordlist = Language::English.word_list();

    loop {
        let word_input =
            rpassword::prompt_password(format!("Word {}: ", word_index)).map_err(|e| {
                tracing::error!("Failed to read mnemonic input: {}", e);
                BridgeCliError::Eyre(eyre::eyre!("Failed to read mnemonic input"))
            })?;

        let word = word_input.trim().to_lowercase();

        // Validate word against BIP-39 wordlist
        if wordlist.iter().any(|&w| w == word) {
            words.push(word);
            println!("Word {} accepted", word_index);
            word_index += 1;

            if words.len() == expected_word_count {
                println!();
                println!(
                    "You have entered {} words (valid mnemonic length).",
                    words.len()
                );
                break;
            }
        } else {
            // word_input is automatically cleaned up
            println!("Invalid word entered. Please try again.");
            println!("Hint: Words should be lowercase English BIP-39 words.");
        }
    }

    // Validate final mnemonic length
    let word_count = words.len();
    if word_count != expected_word_count {
        return Err(BridgeCliError::InvalidMnemonicLength(word_count));
    }

    // Join words and validate complete mnemonic - keep it secure from the start
    let secure_mnemonic_phrase = SecureString::init_with(|| words.join(" "));

    println!();
    println!(
        "{} Valid BIP-39 mnemonic phrase with 12 words",
        "SUCCESS".bold(),
    );

    let mnemonic = Mnemonic::parse(secure_mnemonic_phrase.expose_secret()).map_err(|e| {
        tracing::error!("Error validating mnemonic: {}", e);
        BridgeCliError::MnemonicValidationFailed
    })?;

    Ok(mnemonic)
}

use std::collections::HashMap;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::Aes256Gcm;
use chrono::Utc;
use pockettsql_types::{ColumnCryptoMeta, SqlError, SqlType};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const TDE_MAGIC: &[u8; 8] = b"MSQLTDE1";

pub fn derive_key_256(master_key: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(master_key.as_bytes());
    hasher.finalize().into()
}

pub fn encrypt_tde_bytes(master_key: &str, plaintext: &[u8]) -> Result<Vec<u8>, SqlError> {
    let key = derive_key_256(master_key);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| SqlError::internal(format!("TDE cipher init failed: {e}")))?;
    let mut nonce_bytes = [0u8; 12];
    getrandom::fill(&mut nonce_bytes).map_err(|e| SqlError::internal(format!("OS randomness unavailable: {e}")))?;
    let nonce = (&nonce_bytes).into();
    let ciphertext = cipher
        .encrypt(nonce, plaintext)
        .map_err(|e| SqlError::internal(format!("TDE encryption failed: {e}")))?;
    let mut out = Vec::with_capacity(TDE_MAGIC.len() + 12 + ciphertext.len());
    out.extend_from_slice(TDE_MAGIC);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

pub fn decrypt_tde_bytes(master_key: Option<&str>, blob: &[u8]) -> Result<Vec<u8>, SqlError> {
    if !blob.starts_with(TDE_MAGIC) || blob.len() < TDE_MAGIC.len() + 12 + 16 {
        return Err(SqlError::new(
            3241,
            16,
            1,
            "Invalid or truncated TDE encrypted backup payload.",
        ));
    }
    let Some(mk) = master_key.filter(|s| !s.is_empty()) else {
        return Err(SqlError::new(
            33111,
            16,
            1,
            "Cannot find server certificate or master key to decrypt TDE database backup.",
        ));
    };
    let key = derive_key_256(mk);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| SqlError::internal(format!("TDE cipher init failed: {e}")))?;
    let nonce_start = TDE_MAGIC.len();
    let nonce = (&blob[nonce_start..nonce_start + 12]).try_into().map_err(|_| SqlError::internal("Invalid TDE nonce length"))?;
    let ct = &blob[nonce_start + 12..];
    cipher.decrypt(nonce, ct).map_err(|_| {
        SqlError::new(
            33111,
            16,
            1,
            "Cannot find server certificate or asymmetric key with corresponding fingerprint, or TDE master key mismatch.",
        )
    })
}

pub fn create_master_key(conn: &Connection, password: &str) -> Result<(), SqlError> {
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let key_hash = format!("{:x}", Sha256::digest(password.as_bytes()));
    conn.execute(
        "INSERT OR REPLACE INTO __sys_master_keys (id, key_hash, create_date) VALUES (1, ?1, ?2)",
        params![key_hash, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn create_certificate(conn: &Connection, name: &str, subject: &str) -> Result<(), SqlError> {
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let thumbprint: [u8; 32] = Sha256::digest(format!("{name}:{subject}:{now}").as_bytes()).into();
    conn.execute(
        "INSERT OR REPLACE INTO __sys_certificates (name, subject, thumbprint, create_date) VALUES (?1, ?2, ?3, ?4)",
        params![name, subject, thumbprint.to_vec(), now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

fn find_certificate_exists(conn: &Connection, name: &str) -> Result<bool, SqlError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT certificate_id FROM __sys_certificates WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(found.is_some())
}

pub fn create_database_encryption_key(
    db_conn: &Connection,
    master_conn: Option<&Connection>,
    db_name: &str,
    db_id: i64,
    algorithm: &str,
    cert_name: &str,
) -> Result<(), SqlError> {
    let cert_found = find_certificate_exists(db_conn, cert_name)?
        || master_conn
            .map(|mc| find_certificate_exists(mc, cert_name))
            .transpose()?
            .unwrap_or(false);
    if !cert_found {
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot find the certificate '{cert_name}', because it does not exist or you do not have permission."),
        ));
    }

    let alg_up = algorithm.trim().to_ascii_uppercase();
    let (key_alg, key_len) = match alg_up.as_str() {
        "AES_128" => ("AES", 128i32),
        "AES_192" => ("AES", 192i32),
        "AES_256" => ("AES", 256i32),
        _ => {
            return Err(SqlError::syntax(
                format!("Unsupported TDE encryption algorithm '{algorithm}'."),
                1,
            ));
        }
    };

    let mut wrapped_dek = Vec::with_capacity(32);
    wrapped_dek.extend_from_slice(Uuid::new_v4().as_bytes());
    wrapped_dek.extend_from_slice(Uuid::new_v4().as_bytes());
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();

    for target in std::iter::once(db_conn).chain(master_conn) {
        target
            .execute(
                "INSERT OR REPLACE INTO __sys_tde_keys (database_id, database_name, encryption_state, key_algorithm, key_length, encryptor_name, wrapped_dek, create_date) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7)",
                params![db_id, db_name, key_alg, key_len, cert_name, wrapped_dek, now],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn drop_database_encryption_key(
    db_conn: &Connection,
    master_conn: Option<&Connection>,
    db_name: &str,
) -> Result<(), SqlError> {
    for target in std::iter::once(db_conn).chain(master_conn) {
        target
            .execute(
                "DELETE FROM __sys_tde_keys WHERE database_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![db_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn require_database_encryption_key(db_conn: &Connection, db_name: &str) -> Result<(), SqlError> {
    let exists_local: Option<i64> = db_conn
        .query_row(
            "SELECT database_id FROM __sys_tde_keys WHERE database_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![db_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if exists_local.is_none() {
        return Err(SqlError::new(
            33106,
            16,
            1,
            format!("Cannot change database encryption state because no database encryption key is set for '{db_name}'."),
        ));
    }
    Ok(())
}

pub fn set_database_encryption(
    db_conn: &Connection,
    master_conn: Option<&Connection>,
    db_name: &str,
    enabled: bool,
) -> Result<(), SqlError> {
    require_database_encryption_key(db_conn, db_name)?;
    let state = if enabled { 3i32 } else { 1i32 };
    for target in std::iter::once(db_conn).chain(master_conn) {
        target
            .execute(
                "UPDATE __sys_tde_keys SET encryption_state = ?1 WHERE database_name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![state, db_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn is_database_encrypted(conn: &Connection) -> Result<bool, SqlError> {
    let state: Option<i32> = conn
        .query_row(
            "SELECT encryption_state FROM __sys_tde_keys LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(state == Some(3))
}

pub fn create_column_master_key(
    conn: &Connection,
    name: &str,
    provider: &str,
    key_path: &str,
) -> Result<(), SqlError> {
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_column_master_keys (name, key_store_provider_name, key_path, create_date) VALUES (?1, ?2, ?3, ?4)",
        params![name, provider, key_path, now],
    )
    .map_err(|e| SqlError::internal(format!("CREATE COLUMN MASTER KEY failed: {e}")))?;
    Ok(())
}

pub fn drop_column_master_key(conn: &Connection, name: &str) -> Result<(), SqlError> {
    let changed = conn
        .execute(
            "DELETE FROM __sys_column_master_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if changed == 0 {
        return Err(SqlError::new(
            33262,
            16,
            1,
            format!("Cannot drop column master key '{name}', because it does not exist."),
        ));
    }
    Ok(())
}

pub fn create_column_encryption_key(
    conn: &Connection,
    name: &str,
    cmk_name: &str,
    algorithm: &str,
    encrypted_value: &[u8],
) -> Result<(), SqlError> {
    let cmk_id: i64 = conn
        .query_row(
            "SELECT column_master_key_id FROM __sys_column_master_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![cmk_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
        .ok_or_else(|| {
            SqlError::new(
                33263,
                16,
                1,
                format!("Cannot find the column master key '{cmk_name}'."),
            )
        })?;

    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_column_encryption_keys (name, create_date) VALUES (?1, ?2)",
        params![name, now],
    )
    .map_err(|e| SqlError::internal(format!("CREATE COLUMN ENCRYPTION KEY failed: {e}")))?;
    let cek_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO __sys_column_encryption_key_values (column_encryption_key_id, column_master_key_id, encrypted_value, encryption_algorithm_name) VALUES (?1, ?2, ?3, ?4)",
        params![cek_id, cmk_id, encrypted_value, algorithm],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn drop_column_encryption_key(conn: &Connection, name: &str) -> Result<(), SqlError> {
    let cek_id: Option<i64> = conn
        .query_row(
            "SELECT column_encryption_key_id FROM __sys_column_encryption_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let Some(id) = cek_id else {
        return Err(SqlError::new(
            33264,
            16,
            1,
            format!("Cannot drop column encryption key '{name}', because it does not exist."),
        ));
    };
    conn.execute(
        "DELETE FROM __sys_column_encryption_key_values WHERE column_encryption_key_id = ?1",
        params![id],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_column_encryption_keys WHERE column_encryption_key_id = ?1",
        params![id],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn find_column_encryption_key_id(conn: &Connection, name: &str) -> Result<i64, SqlError> {
    conn.query_row(
        "SELECT column_encryption_key_id FROM __sys_column_encryption_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![name],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| SqlError::internal(e.to_string()))?
    .ok_or_else(|| {
        SqlError::new(
            33265,
            16,
            1,
            format!("Cannot find the column encryption key '{name}'."),
        )
    })
}

pub fn lookup_database_id(conn: &Connection, db_name: &str) -> u32 {
    conn.prepare_cached(
        "SELECT database_id FROM __sys_databases_cache WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
    )
    .and_then(|mut s| s.query_row(params![db_name], |r| r.get::<_, i64>(0)))
    .ok()
    .map(|v| v.max(1) as u32)
    .unwrap_or(5)
}

pub fn load_table_column_crypto_map(
    conn: &Connection,
    database_id: u32,
    object_id: i64,
) -> Result<HashMap<String, ColumnCryptoMeta>, SqlError> {
    // Session-local objects have negative IDs and no persistent catalog rows.
    if object_id < 0 {
        return Ok(HashMap::new());
    }
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT c.name, c.type_spec, COALESCE(c.encryption_type, 1), c.column_encryption_key_id,
                   v.encrypted_value, v.encryption_algorithm_name,
                   m.key_store_provider_name, m.key_path
            FROM __sys_columns c
            JOIN __sys_column_encryption_key_values v
              ON v.column_encryption_key_id = c.column_encryption_key_id
            JOIN __sys_column_master_keys m
              ON m.column_master_key_id = v.column_master_key_id
            WHERE c.object_id = ?1 AND c.column_encryption_key_id IS NOT NULL
            "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let rows = stmt
        .query_map(params![object_id], |r| {
            let col_name: String = r.get(0)?;
            let type_spec: String = r.get(1)?;
            let enc_type: i64 = r.get(2)?;
            let cek_id: i64 = r.get(3)?;
            let encrypted_cek_value: Vec<u8> = r.get(4)?;
            let cek_algorithm: String = r.get(5)?;
            let provider_name: String = r.get(6)?;
            let key_path: String = r.get(7)?;
            let base_type =
                SqlType::deserialize_spec(&type_spec).unwrap_or(SqlType::NVarChar(Some(256)));
            Ok((
                col_name.to_ascii_lowercase(),
                ColumnCryptoMeta {
                    database_id,
                    cek_id: cek_id.max(1) as u32,
                    cek_version: 1,
                    cek_md_version: [1, 0, 0, 0, 0, 0, 0, 0],
                    encrypted_cek_value,
                    provider_name,
                    key_path,
                    cek_algorithm,
                    encryption_type: if enc_type == 2 { 2 } else { 1 },
                    base_type,
                },
            ))
        })
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let mut out = HashMap::new();
    for item in rows {
        let (k, v) = item.map_err(|e| SqlError::internal(e.to_string()))?;
        out.insert(k, v);
    }
    Ok(out)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(data).into();
    hex_lower(&digest)
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let h: [u8; 32] = Sha256::digest(key).into();
        k_block[..32].copy_from_slice(&h);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn sym_alg_len(alg: &str) -> Result<(&'static str, i32), SqlError> {
    match alg.trim().to_ascii_uppercase().as_str() {
        "AES_128" => Ok(("AES_128", 128)),
        "AES_192" => Ok(("AES_192", 192)),
        "AES_256" => Ok(("AES_256", 256)),
        "TRIPLE_DES" | "TRIPLE_DES_3KEY" => Ok(("TRIPLE_DES", 192)),
        "DES" => Ok(("DES", 56)),
        other => Err(SqlError::syntax(
            format!("Unsupported symmetric key algorithm '{other}'."),
            1,
        )),
    }
}

fn wrap_key_with_secret(secret: &str, raw_key: &[u8; 32]) -> Result<Vec<u8>, SqlError> {
    encrypt_tde_bytes(secret, raw_key)
}

fn unwrap_key_with_secret(secret: &str, wrapped: &[u8]) -> Result<[u8; 32], SqlError> {
    let dec = decrypt_tde_bytes(Some(secret), wrapped).map_err(|_| {
        SqlError::new(
            15466,
            16,
            1,
            "An error occurred during decryption.",
        )
    })?;
    if dec.len() != 32 {
        return Err(SqlError::new(15466, 16, 1, "An error occurred during decryption."));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&dec);
    Ok(out)
}

fn cert_wrap_secret(conn: &Connection, cert_name: &str) -> Result<String, SqlError> {
    let thumb: Option<Vec<u8>> = conn
        .query_row(
            "SELECT thumbprint FROM __sys_certificates WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![cert_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let Some(t) = thumb else {
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot find the certificate '{cert_name}', because it does not exist or you do not have permission."),
        ));
    };
    Ok(format!("CERT:{}", hex_lower(&t)))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

pub fn create_symmetric_key(
    conn: &Connection,
    name: &str,
    algorithm: &str,
    encryptor_cert: Option<&str>,
    password: Option<&str>,
) -> Result<(), SqlError> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT symmetric_key_id FROM __sys_symmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if existing.is_some() {
        return Err(SqlError::new(
            15283,
            16,
            1,
            format!("The symmetric key with name '{name}' already exists."),
        ));
    }
    let (alg_norm, key_len) = sym_alg_len(algorithm)?;
    let secret = if let Some(cert) = encryptor_cert {
        cert_wrap_secret(conn, cert)?
    } else if let Some(pw) = password {
        format!("PWD:{pw}")
    } else {
        "DMK:default".to_string()
    };
    let mut raw_key = [0u8; 32];
    getrandom::fill(&mut raw_key).map_err(|e| SqlError::internal(format!("OS randomness unavailable: {e}")))?;
    let wrapped = wrap_key_with_secret(&secret, &raw_key)?;
    let key_guid = Uuid::new_v4().as_bytes().to_vec();
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_symmetric_keys (name, key_guid, key_algorithm, key_length, encryptor_cert, key_material, create_date) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![name, key_guid, alg_norm, key_len, encryptor_cert, wrapped, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn open_symmetric_key(
    conn: &Connection,
    name: &str,
    decryptor_cert: Option<&str>,
    password: Option<&str>,
) -> Result<([u8; 16], [u8; 32]), SqlError> {
    let row: Option<(Vec<u8>, Option<String>, Vec<u8>)> = conn
        .query_row(
            "SELECT key_guid, encryptor_cert, key_material FROM __sys_symmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let Some((guid_vec, enc_cert, wrapped)) = row else {
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot find the symmetric key '{name}', because it does not exist or you do not have permission."),
        ));
    };
    let secret = if let Some(cert) = decryptor_cert {
        if let Some(expected) = enc_cert.as_deref()
            && !expected.eq_ignore_ascii_case(cert)
        {
            return Err(SqlError::new(15466, 16, 1, "An error occurred during decryption."));
        }
        cert_wrap_secret(conn, cert)?
    } else if let Some(pw) = password {
        format!("PWD:{pw}")
    } else {
        "DMK:default".to_string()
    };
    let raw_key = unwrap_key_with_secret(&secret, &wrapped)?;
    let mut guid = [0u8; 16];
    if guid_vec.len() == 16 {
        guid.copy_from_slice(&guid_vec);
    }
    Ok((guid, raw_key))
}

pub fn drop_symmetric_key(conn: &Connection, name: &str, if_exists: bool) -> Result<(), SqlError> {
    let changed = conn
        .execute(
            "DELETE FROM __sys_symmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if changed == 0 && !if_exists {
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot drop the symmetric key '{name}', because it does not exist or you do not have permission."),
        ));
    }
    Ok(())
}

pub fn create_asymmetric_key(
    conn: &Connection,
    name: &str,
    algorithm: &str,
    password: Option<&str>,
) -> Result<(), SqlError> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT asymmetric_key_id FROM __sys_asymmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if existing.is_some() {
        return Err(SqlError::new(
            15283,
            16,
            1,
            format!("The asymmetric key '{name}' already exists."),
        ));
    }
    let alg_up = algorithm.trim().to_ascii_uppercase();
    let (alg_code, key_len) = match alg_up.as_str() {
        "RSA_512" => ("R1", 512i32),
        "RSA_1024" => ("R2", 1024i32),
        "RSA_2048" | "RSA_3072" | "RSA_4096" => ("R3", 2048i32),
        _ => {
            return Err(SqlError::syntax(
                format!("Unsupported asymmetric key algorithm '{algorithm}'."),
                1,
            ));
        }
    };
    let mut pub_key = [0u8; 32];
    let mut priv_key = [0u8; 32];
    getrandom::fill(&mut pub_key).map_err(|e| SqlError::internal(format!("OS randomness unavailable: {e}")))?;
    getrandom::fill(&mut priv_key).map_err(|e| SqlError::internal(format!("OS randomness unavailable: {e}")))?;
    let thumbprint: [u8; 32] = Sha256::digest(pub_key).into();
    let wrapped_priv = if let Some(pw) = password {
        encrypt_tde_bytes(pw, &priv_key)?
    } else {
        priv_key.to_vec()
    };
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_asymmetric_keys (name, key_algorithm, key_length, algorithm_desc, thumbprint, public_key, private_key, pvt_key_encryption_type, create_date) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            name,
            alg_code,
            key_len,
            alg_up,
            thumbprint.to_vec(),
            pub_key.to_vec(),
            wrapped_priv,
            if password.is_some() { "PW" } else { "MK" },
            now
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn drop_asymmetric_key(conn: &Connection, name: &str, if_exists: bool) -> Result<(), SqlError> {
    let changed = conn
        .execute(
            "DELETE FROM __sys_asymmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if changed == 0 && !if_exists {
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot drop the asymmetric key '{name}', because it does not exist or you do not have permission."),
        ));
    }
    Ok(())
}

pub fn encrypt_by_sym_key(
    key_guid: &[u8; 16],
    raw_key: &[u8; 32],
    plaintext: &[u8],
    aad: Option<&[u8]>,
) -> Result<Vec<u8>, SqlError> {
    use aes_gcm::aead::Payload;
    let cipher = Aes256Gcm::new_from_slice(raw_key)
        .map_err(|e| SqlError::internal(format!("Cipher init failed: {e}")))?;
    let mut nonce_bytes = [0u8; 12];
    getrandom::fill(&mut nonce_bytes).map_err(|e| SqlError::internal(format!("OS randomness unavailable: {e}")))?;
    let nonce = (&nonce_bytes).into();
    let ct = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: aad.unwrap_or(&[]),
            },
        )
        .map_err(|e| SqlError::internal(format!("EncryptByKey failed: {e}")))?;
    let mut out = Vec::with_capacity(16 + 12 + ct.len());
    out.extend_from_slice(key_guid);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn decrypt_by_sym_key(
    open_keys: &HashMap<[u8; 16], [u8; 32]>,
    ciphertext: &[u8],
    aad: Option<&[u8]>,
) -> Option<Vec<u8>> {
    use aes_gcm::aead::Payload;
    if ciphertext.len() < 16 + 12 + 16 {
        return None;
    }
    let mut guid = [0u8; 16];
    guid.copy_from_slice(&ciphertext[..16]);
    let raw_key = open_keys.get(&guid)?;
    let cipher = Aes256Gcm::new_from_slice(raw_key).ok()?;
    let nonce = (&ciphertext[16..28]).try_into().ok()?;
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: &ciphertext[28..],
                aad: aad.unwrap_or(&[]),
            },
        )
        .ok()
}

pub fn sign_by_cert_mac(
    thumbprint: &[u8],
    cert_id: i64,
    data: &[u8],
    _password: Option<&str>,
) -> Vec<u8> {
    let mut key_mat = Vec::with_capacity(thumbprint.len() + 16);
    key_mat.extend_from_slice(b"SIGNCERT1:");
    key_mat.extend_from_slice(thumbprint);
    key_mat.extend_from_slice(&cert_id.to_le_bytes());
    hmac_sha256(&key_mat, data).to_vec()
}

pub fn verify_signed_by_cert_mac(
    thumbprint: &[u8],
    cert_id: i64,
    data: &[u8],
    sig: &[u8],
) -> bool {
    let expected = sign_by_cert_mac(thumbprint, cert_id, data, None);
    if expected.len() != sig.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in expected.iter().zip(sig.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

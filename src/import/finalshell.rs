//! FinalShell's legacy DES formats are supported only for migration.
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use des::{
    cipher::{BlockCipherDecrypt, KeyInit},
    Des,
};
use serde_json::Value;
use zeroize::Zeroizing;

use super::{folder, json_string, port, session, Document, Report};
use crate::t;

pub(super) fn parse(documents: &[Document], report: &mut Report) {
    let mut records = Vec::new();
    for doc in documents {
        match serde_json::from_str::<Value>(&doc.text) {
            Ok(data) => {
                let mut values = Vec::new();
                flatten(data, &mut values);
                records.extend(values.into_iter().map(|v| (doc, v)));
            }
            Err(_) => {
                report.skipped += 1;
                report.warnings.push(t!(
                    "Could not parse configuration file: {0}",
                    doc.path.display()
                ));
            }
        }
    }
    let mut folders = BTreeMap::new();
    let mut physical = BTreeMap::new();
    for (doc, object) in &records {
        if is_folder_record(doc, object) {
            let id = json_string(object, &["id"]);
            let name = json_string(object, &["name"]);
            let parent = json_string(object, &["parent_id", "parentId"]);
            if !id.is_empty() && !name.is_empty() {
                folders.insert(id.clone(), (parent, name));
            }
            if doc.path.file_name().is_some_and(|s| s == "folder.json") {
                physical.insert(doc.path.parent().unwrap_or(Path::new("")).to_path_buf(), id);
            }
        }
    }
    for (doc, object) in &records {
        if is_folder_record(doc, object) {
            continue;
        }
        if object.get("deleted").and_then(Value::as_bool) == Some(true) {
            report.skipped += 1;
            continue;
        }
        let host = json_string(object, &["host", "address"]);
        if host.is_empty() {
            // Metadata is not a connection. Report malformed connection records.
            if doc.path.to_string_lossy().contains("connect_config") || object.get("host").is_some()
            {
                report.skipped += 1;
                report
                    .warnings
                    .push(t!("Skipped a connection with an invalid host or port.").into());
            }
            continue;
        }
        let kind = json_string(object, &["type", "protocol"]);
        if !kind.is_empty()
            && kind != "100"
            && !kind.eq_ignore_ascii_case("ssh")
            && !kind.eq_ignore_ascii_case("ssh2")
        {
            report.skipped += 1;
            continue;
        }
        let mut s = session(
            &json_string(object, &["name"]),
            &host,
            &json_string(object, &["user_name", "username", "user"]),
        );
        s.port = match port(&json_string(object, &["port"])) {
            Ok(p) => p,
            Err(_) => {
                report.skipped += 1;
                report
                    .warnings
                    .push(t!("Skipped a connection with an invalid host or port.").into());
                continue;
            }
        };
        let mut warnings = Vec::new();
        let mut parent = json_string(object, &["parent_id", "parentId"]);
        if parent.is_empty() {
            if let Some(id) = physical.get(doc.path.parent().unwrap_or(Path::new(""))) {
                parent = id.clone();
            }
        }
        let mut parts = Vec::new();
        let mut seen = HashSet::new();
        let mut complete = true;
        while !parent.is_empty() && parent != "0" && parent != "root" {
            if parts.len() >= 64 || !seen.insert(parent.clone()) {
                complete = false;
                break;
            }
            let Some((next, name)) = folders.get(&parent) else {
                complete = false;
                break;
            };
            parts.push(name.clone());
            parent = next.clone();
        }
        parts.reverse();
        s.folder = if !parts.is_empty() {
            parts.join("/")
        } else {
            folder(doc)
        };
        if !complete {
            warnings.push(
                t!("Some FinalShell folder metadata is missing; check the imported group.").into(),
            );
        }
        s.private_key = json_string(
            object,
            &[
                "private_key_path",
                "privateKeyPath",
                "key_path",
                "identity_file",
            ],
        );
        let auth = json_string(object, &["authentication"]);
        let key_id = json_string(object, &["secret_key_id"]);
        if s.private_key.is_empty() && (!key_id.is_empty() || auth == "3") {
            warnings.push(t!("FinalShell private key references cannot be migrated; select an OpenSSH private key in session properties.").into());
        }
        let encrypted = json_string(object, &["password"]);
        // A FinalShell account password is not the private-key passphrase.
        if !encrypted.is_empty() && key_id.is_empty() && auth != "3" {
            if let Some(password) = decode_password(&encrypted) {
                s.password = password.to_string();
            } else {
                warnings.push(t!("FinalShell password format is unsupported; enter the password when connecting.").into());
            }
        }
        if object
            .get("proxy_id")
            .is_some_and(|v| !v.is_null() && v != "" && v != "0" && v != 0)
            || object
                .get("port_forwarding")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        {
            warnings.push(
                t!("Passwords, proxies and advanced settings must be configured manually.").into(),
            );
        }
        report.add(s, warnings);
    }
}

fn is_folder(v: &Value) -> bool {
    v.get("folder")
        .is_some_and(|v| v == true || v == 1 || v == "true")
        || json_string(v, &["type"]) == "folder"
}

fn is_folder_record(doc: &Document, v: &Value) -> bool {
    is_folder(v)
        || (doc.path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name == "folder.json" || name.ends_with("_folder_config.json")
        }) && json_string(v, &["host", "address"]).is_empty())
}

fn flatten(value: Value, result: &mut Vec<Value>) {
    match value {
        Value::Array(values) => {
            for value in values {
                flatten(value, result);
            }
        }
        Value::Object(mut object) => {
            if object.contains_key("host")
                || object.contains_key("address")
                || object.contains_key("folder")
                || object.contains_key("id")
            {
                result.push(Value::Object(object));
            } else {
                for key in ["connections", "sessions", "folders", "data"] {
                    if let Some(value) = object.remove(key) {
                        flatten(value, result);
                    }
                }
            }
        }
        _ => {}
    }
}

struct JavaRandom(u64);
impl JavaRandom {
    fn new(seed: i64) -> Self {
        Self((seed as u64 ^ 0x5deece66d) & ((1 << 48) - 1))
    }
    fn next(&mut self, bits: u32) -> u32 {
        self.0 = self.0.wrapping_mul(0x5deece66d).wrapping_add(11) & ((1 << 48) - 1);
        (self.0 >> (48 - bits)) as u32
    }
    fn long(&mut self) -> i64 {
        ((self.next(32) as i32 as i64) << 32).wrapping_add(self.next(32) as i32 as i64)
    }
    fn int(&mut self, bound: i32) -> i32 {
        loop {
            let bits = self.next(31) as i32;
            let value = bits % bound;
            if bits.wrapping_sub(value).wrapping_add(bound - 1) >= 0 {
                return value;
            }
        }
    }
}

fn derived_key(header: &[u8]) -> Option<[u8; 8]> {
    let signed = |i: usize| header[i] as i8 as i64;
    let divisor = JavaRandom::new(signed(5)).int(127) as i64;
    if divisor == 0 {
        return None;
    }
    let mut random = JavaRandom::new(3_680_984_568_597_093_857 / divisor);
    for _ in 0..signed(0).max(0) {
        random.long();
    }
    let mut second = JavaRandom::new(random.long());
    let numbers = [
        signed(4),
        second.long(),
        signed(7),
        signed(3),
        second.long(),
        signed(1),
        random.long(),
        signed(2),
    ];
    let mut data = Vec::with_capacity(64);
    for number in numbers {
        data.extend_from_slice(&number.to_be_bytes());
    }
    Some(md5::compute(&data).0[..8].try_into().unwrap())
}

fn decrypt(key: &[u8; 8], ciphertext: &[u8]) -> Option<Zeroizing<String>> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(8) {
        return None;
    }
    let cipher = Des::new_from_slice(key).ok()?;
    let mut plain = Zeroizing::new(ciphertext.to_vec());
    for chunk in plain.as_chunks_mut::<8>().0 {
        cipher.decrypt_block(chunk.into());
    }
    let padding = *plain.last()? as usize;
    if padding == 0
        || padding > 8
        || !plain[plain.len() - padding..]
            .iter()
            .all(|b| *b as usize == padding)
    {
        return None;
    }
    let len = plain.len() - padding;
    plain.truncate(len);
    let text = std::str::from_utf8(&plain).ok()?;
    if text.chars().any(|c| c == '\0') {
        return None;
    }
    Some(Zeroizing::new(text.to_string()))
}

fn decode_password(encoded: &str) -> Option<Zeroizing<String>> {
    let bytes = STANDARD.decode(encoded.trim()).ok()?;
    if bytes.len() >= 16 {
        if let Some(key) = derived_key(&bytes[..8]) {
            if let Some(password) = decrypt(&key, &bytes[8..]) {
                return Some(password);
            }
        }
    }
    let key: [u8; 8] = md5::compute(b"finashell").0[..8].try_into().unwrap();
    decrypt(&key, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_random_matches_java_util_random() {
        assert_eq!(JavaRandom::new(0).long(), -4962768465676381896);
        assert_eq!(JavaRandom::new(0).int(127), 24);
        assert!(decode_password("").is_none());
        assert!(decode_password("not a password").is_none());
    }

    #[test]
    fn derived_key_matches_independent_reference() {
        assert_eq!(
            derived_key(&[0, 1, 2, 3, 4, 5, 6, 7]).unwrap(),
            [0x11, 0xef, 0x6c, 0x41, 0xc7, 0x0d, 0xdc, 0x16]
        );
    }

    #[test]
    fn decrypts_legacy_and_header_formats_with_unicode() {
        // Test vectors generated with .NET DES/ECB/PKCS7, independently of Rust.
        for vector in [
            "AAECAwQFBgcC5We+rle4Xg7YK6YzTXHH",
            "JZOfi8VW8r4a23OW6XUy9A==",
        ] {
            assert_eq!(&*decode_password(vector).unwrap(), "迁移-test!");
        }
        assert!(decrypt(&[0x11, 0xef, 0x6c, 0x41, 0xc7, 0x0d, 0xdc, 0x16], &[0; 8]).is_none());
    }
}

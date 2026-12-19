//! [Token Module]
//! API 키 발급/검증/폐기 스토어.
//! - 키는 SHA-256 해시로만 저장하며, 평문은 발급 시 1회만 반환됩니다.
//! - 저장 위치: ~/.config/mlx-dynamic-swapper/tokens.json
//! - 발급된 키가 하나도 없으면 프록시 인증은 비활성 (기존 사용자 마이그레이션 편의).

use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// 토큰 메타데이터 (평문 키는 저장하지 않음)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenMeta {
    pub id: String,
    pub name: String,
    /// 평문 키 앞 12자 (UI 표시용, 전체 키는 알 수 없음)
    pub key_prefix: String,
    /// 평문 키 전체의 SHA-256 hex
    pub key_hash: String,
    /// 발급 시각 (unix seconds)
    pub created_at: u64,
    /// 마지막 사용 시각 (unix seconds)
    pub last_used_at: Option<u64>,
}

/// API 응답용 토큰 메타데이터 — `key_hash`를 절대 노출하지 않는다.
/// (내부 `TokenMeta`는 파일 저장용이므로 해시를 유지하고, API 직렬화는 이 DTO로만 수행)
#[derive(Debug, Clone, Serialize)]
pub struct TokenMetaPublic {
    pub id: String,
    pub name: String,
    pub key_prefix: String,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
}

impl From<&TokenMeta> for TokenMetaPublic {
    fn from(t: &TokenMeta) -> Self {
        Self {
            id: t.id.clone(),
            name: t.name.clone(),
            key_prefix: t.key_prefix.clone(),
            created_at: t.created_at,
            last_used_at: t.last_used_at,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TokenFile {
    tokens: Vec<TokenMeta>,
}

pub struct TokenStore {
    path: PathBuf,
    tokens: Vec<TokenMeta>,
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// 상수 시간 비교 (해시 비교 타이밍 공격 완화)
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_hex(len: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| format!("{:02x}", rng.gen::<u8>()))
        .collect()
}

impl TokenStore {
    /// 디스크에서 로드 (파일 없으면 빈 스토어)
    pub fn load() -> Self {
        let path = Self::default_path();
        let tokens = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<TokenFile>(&s).ok())
            .map(|f| f.tokens)
            .unwrap_or_default();
        if !tokens.is_empty() {
            info!(
                "🔑 Loaded {} API token(s) from {}",
                tokens.len(),
                path.display()
            );
        }
        Self { path, tokens }
    }

    fn default_path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        Path::new(&home)
            .join(".config")
            .join("mlx-dynamic-swapper")
            .join("tokens.json")
    }

    /// 발급된 키가 하나라도 있는지 (프록시 인증 활성화 여부)
    pub fn has_tokens(&self) -> bool {
        !self.tokens.is_empty()
    }

    /// 새 키 발급. (공개 메타데이터, 평문 키) 반환 — 평문은 이 호출 외에는 복구 불가.
    pub fn issue(&mut self, name: &str) -> (TokenMetaPublic, String) {
        let plain = format!("sk-mlx-{}", random_hex(24));
        let meta = TokenMeta {
            id: random_hex(8),
            name: name.to_string(),
            key_prefix: plain.chars().take(12).collect(),
            key_hash: sha256_hex(&plain),
            created_at: now_secs(),
            last_used_at: None,
        };
        self.tokens.push(meta.clone());
        self.save();
        info!("🔑 Issued API token '{}' (id={})", name, meta.id);
        (TokenMetaPublic::from(&meta), plain)
    }

    /// 평문 키 검증. 성공 시 토큰의 마지막 사용 시각을 갱신하고 id 반환.
    pub fn verify(&mut self, key: &str) -> Option<String> {
        let hash = sha256_hex(key);
        let idx = self.tokens.iter().position(|t| {
            ct_eq(hash.as_bytes(), t.key_hash.as_bytes())
        })?;
        self.tokens[idx].last_used_at = Some(now_secs());
        self.save();
        Some(self.tokens[idx].id.clone())
    }

    /// id로 토큰 폐기. 성공 여부 반환.
    pub fn revoke(&mut self, id: &str) -> bool {
        let before = self.tokens.len();
        self.tokens.retain(|t| t.id != id);
        if self.tokens.len() < before {
            self.save();
            info!("🔑 Revoked API token id={}", id);
            true
        } else {
            false
        }
    }

    /// 공개 메타데이터 목록 (key_hash 미포함)
    pub fn list(&self) -> Vec<TokenMetaPublic> {
        self.tokens.iter().map(TokenMetaPublic::from).collect()
    }

    /// 테스트용 임의 경로 스토어 (실제 ~/.config 파일과 격리)
    #[cfg(test)]
    pub fn new_for_test(path: PathBuf) -> Self {
        Self { path, tokens: vec![] }
    }

    fn save(&self) {
        if let Some(parent) = self.path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                warn!("Failed to create token dir: {e}");
                return;
            }
        }
        let file = TokenFile {
            tokens: self.tokens.clone(),
        };
        match serde_json::to_string_pretty(&file) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&self.path, json) {
                    warn!("Failed to write tokens.json: {e}");
                }
            }
            Err(e) => warn!("Failed to serialize tokens: {e}"),
        }
        // 키 해시 파일은 평문보다 노출 위험이 낮지만, 소유자만 읽을 수 있게 제한
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> TokenStore {
        let path = std::env::temp_dir().join(format!("mlx-tokens-test-{name}.json"));
        let _ = std::fs::remove_file(&path);
        TokenStore {
            path,
            tokens: vec![],
        }
    }

    #[test]
    fn issue_verify_revoke_cycle() {
        let mut store = temp_store("cycle");
        assert!(!store.has_tokens());

        let (meta, plain) = store.issue("test-key");
        assert!(store.has_tokens());
        assert!(plain.starts_with("sk-mlx-"));
        assert_eq!(meta.key_prefix, plain.chars().take(12).collect::<String>());

        // 잘못된 키는 거부
        assert!(store.verify("sk-mlx-wrong").is_none());
        // 올바른 키는 accepted + last_used 갱신
        let id = store.verify(&plain).expect("valid key must verify");
        assert_eq!(id, meta.id);
        assert!(store.list()[0].last_used_at.is_some());

        // 폐기 후 검증 실패
        assert!(store.revoke(&meta.id));
        assert!(!store.has_tokens());
        assert!(store.verify(&plain).is_none());

        let _ = std::fs::remove_file(&store.path);
    }

    #[test]
    fn persistence_roundtrip() {
        let mut store = temp_store("persist");
        let (_meta, plain) = store.issue("persist-key");
        drop(store);

        let loaded = TokenStore {
            path: std::env::temp_dir().join("mlx-tokens-test-persist.json"),
            tokens: vec![],
        };
        // load()는 기본 경로를 읽으므로 여기서는 파일 직접 파싱 확인
        let content = std::fs::read_to_string(&loaded.path).unwrap();
        let file: TokenFile = serde_json::from_str(&content).unwrap();
        assert_eq!(file.tokens.len(), 1);
        assert_eq!(file.tokens[0].name, "persist-key");
        // 평문 키가 파일에 포함되어선 안 됨
        assert!(!content.contains(&plain));

        let _ = std::fs::remove_file(&loaded.path);
    }

    #[test]
    fn public_meta_never_exposes_key_hash() {
        let mut store = temp_store("public-meta");
        let (meta, plain) = store.issue("hash-check");
        // 공개 DTO 직렬화 결과에 key_hash 필드가 없어야 함
        let json = serde_json::to_value(&meta).unwrap();
        assert!(json.get("key_hash").is_none(), "key_hash must not leak");
        assert_eq!(json["id"], meta.id);
        assert_eq!(json["key_prefix"], meta.key_prefix);
        // 평문 키는 어디에도 포함되지 않아야 함
        let s = json.to_string();
        assert!(!s.contains(&plain));
        let _ = std::fs::remove_file(&store.path);
    }
}
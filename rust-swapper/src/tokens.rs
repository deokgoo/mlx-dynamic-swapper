//! [Token Module]
//! API 키 발급/검증/폐기 스토어.
//! - 키는 SHA-256 해시로만 저장하며, 평문은 발급 시 1회만 반환됩니다.
//! - 저장 위치: ~/.config/mlx-dynamic-swapper/tokens.json
//! - 발급된 키가 하나도 없으면 프록시 인증은 비활성 (기존 사용자 마이그레이션 편의).
//!
//! [보장 — blocker 4/5]
//! - 파일 부재 → 빈 스토어 (인증 비활성, 기존 동작 유지).
//! - 파일 존재 + 파싱/검증 실패 → fail-closed: 데몬은 기동하되 모든 프록시
//!   요청은 401, 관리 API는 500. 조용한 빈 스토어 폴백은 금지 — 손상 파일을
//!   "키 없음"으로 오인하면 인증이 우회되기 때문. (시작 거부 대신 always-401
//!   선택: tray 앱/모니터링은 살아있게 두고 키는 절대 통과시키지 않음)
//! - 저장은 원자적: temp 파일(O_EXCL, 0600) 생성 → fsync → rename.
//!   기존 tokens.json이 symlink라도 rename은 symlink 자체를 교체하므로
//!   symlink 대상 파일에는 쓰지 않는다.
//! - `last_used_at`는 메모리 전용으로 갱신하며 디스크에 영속하지 않는다
//!   (인증 요청마다/락 보유 중 디스크 쓰기를 피하기 위해; 재시작 시 초기화됨).
//! - Disk I/O는 전부 락 밖에서 수행한다: `issue`/`revoke`는 메모리만 변경하고
//!   스냅샷을 반환하며, 핸들러가 락을 푼 뒤 `save_to()`로 저장하고 실패 시
//!   `restore()`로 롤백한다.
//! - 단, issue/revoke 핸들러는 "메모리 변경 → 저장 → (실패 시) 롤백" 전 과정을
//!   전용 쓰기 락으로 직렬화한다(blocker B) — 동시 요청이 서로의 tmp를 지우거나
//!   다른 요청의 변경을 롤백하는 것을 막는다. verify()는 이 락을 잡지 않으므로
//!   프록시 성능에 영향이 없고, "I/O는 TokenStore 락 밖" 원칙도 유지된다.

use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{error, info, warn};

/// 토큰 표시 이름 최대 길이 (문자 수 기준). 발급/rename 공통 상한.
pub const MAX_TOKEN_NAME_LEN: usize = 128;

/// 토큰 이름 검증. trim 후 비어 있거나 상한을 넘으면 Err.
/// 핸들러(400)와 스토어(방어선)가 같은 기준을 쓴다.
pub fn validate_token_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("name must not be empty".to_string());
    }
    if trimmed.chars().count() > MAX_TOKEN_NAME_LEN {
        return Err(format!(
            "name must be at most {MAX_TOKEN_NAME_LEN} characters"
        ));
    }
    Ok(())
}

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
    /// 마지막 사용 시각 (unix seconds) — 메모리 전용 (영속하지 않음)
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
    fn from(m: &TokenMeta) -> Self {
        Self {
            id: m.id.clone(),
            name: m.name.clone(),
            key_prefix: m.key_prefix.clone(),
            created_at: m.created_at,
            last_used_at: m.last_used_at,
        }
    }
}

/// 파일에 저장되는 구조
#[derive(Debug, Serialize, Deserialize)]
struct TokenFile {
    tokens: Vec<TokenMeta>,
}

/// 로드 실패 사유 (fail-closed 판단용)
#[derive(Debug)]
pub enum LoadError {
    /// 파일이 손상되었거나 스키마/검증 실패
    Corrupt(String),
    /// 파일을 읽을 수 없음 (권한 등)
    Io(std::io::Error),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Corrupt(m) => write!(f, "corrupt tokens file: {m}"),
            LoadError::Io(e) => write!(f, "tokens file unreadable: {e}"),
        }
    }
}

pub struct TokenStore {
    path: PathBuf,
    tokens: Vec<TokenMeta>,
    /// 파일 존재 + 파싱/검증 실패 → true. 이 상태에서는 어떤 키도 통과하지
    /// 못하고 (프록시 401) 관리 API도 500을 반환한다.
    load_failed: bool,
}

impl TokenStore {
    /// 기본 경로(~/.config/mlx-dynamic-swapper/tokens.json)로 스토어를 연다.
    pub fn new() -> Self {
        Self::open(tokens_path())
    }

    /// 임의 경로로 스토어를 연다 (테스트에서 실제 ~/.config 파일과 격리용).
    pub fn open(path: PathBuf) -> Self {
        match load_from(&path) {
            Ok(loaded) => {
                info!(count = loaded.tokens.len(), "API token store loaded");
                // 후속 1 (PR #19): rescue된 id를 로드 시점에 즉시 영속화한다.
                // 메모리에서만 구제하면 다음 issue/revoke 저장 전까지 파일에
                // 중복 id가 남아, 재시작마다 다른 id로 재구제된다 — id를 외부에
                // 기록한 자동화가 재시작마다 깨진다.
                // 저장 실패 시 fail-closed로 잠그지 않는다: 키(해시)는 유효하므로
                // 경고만 남기고 메모리 구제 상태로 계속 동작한다 (읽기 전용
                // 파일에서도 구제 키 인증은 통과하고 신규 발급만 거부되는 동작 유지).
                if loaded.rescued > 0 {
                    match save_to(&path, &loaded.tokens) {
                        Ok(()) => info!(
                            rescued = loaded.rescued,
                            "duplicate token ids rescued on load and persisted"
                        ),
                        Err(e) => warn!(
                            rescued = loaded.rescued,
                            error = %e,
                            "duplicate token ids rescued in memory but persisting failed — \
                             continuing with rescued state (ids may change on next restart)"
                        ),
                    }
                }
                Self {
                    path,
                    tokens: loaded.tokens,
                    load_failed: false,
                }
            }
            Err(err) => {
                error!(
                    path = %path.display(),
                    "{err} — fail-closed: 모든 프록시 요청은 401, 관리 API는 500입니다. \
                     파일을 복구하거나 삭제한 뒤 데몬을 재시작하세요."
                );
                Self {
                    path,
                    tokens: Vec::new(),
                    load_failed: true,
                }
            }
        }
    }

    /// 테스트용 별칭.
    #[cfg(test)]
    pub fn new_for_test(path: PathBuf) -> Self {
        Self::open(path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 로드 실패 상태 여부 (fail-closed). true면 인증/관리 API 모두 거부.
    pub fn load_failed(&self) -> bool {
        self.load_failed
    }

    /// 발급된 토큰이 하나라도 있는지 (없으면 프록시 인증 비활성).
    /// 단, `load_failed`이면 프록시 핸들러가 이 값과 무관하게 401을 반환한다.
    pub fn has_tokens(&self) -> bool {
        !self.tokens.is_empty()
    }

    /// [메모리 전용] 새 API 키 발급. 평문 키는 이 시점에만 존재.
    /// 디스크 쓰기는 하지 않는다 — 핸들러가 락 밖에서 `save_to()`로 저장하고,
    /// 실패 시 `restore(prev)`로 롤백해야 한다.
    pub fn issue(&mut self, name: &str) -> Result<(TokenMetaPublic, String), String> {
        validate_token_name(name)?;
        if self.load_failed {
            return Err("token store load failed — issue disabled (fail-closed)".into());
        }
        let raw_key = generate_key();
        let key_hash = hash_key(&raw_key);
        // blocker A: id는 키와 무관한 엔트로피(8바이트 랜덤 hex = 64bit)를 쓴다.
        // 옛 포맷 `tok_{raw_key[..8]}`은 키가 항상 "sk-mlx-…"로 시작해
        // 실제 고유흐도가 16개에 불과했다 → id 중복 발생 → revoke가 동일 id를
        // 전부 삭제하고, 로드 검증이 중복을 손상으로 취급해 재시작 후 전 키가
        // 잠기는 fail-closed 강제가 벌어졌다. 기존 id와 충돌하면 재생성한다.
        let id = loop {
            let candidate = format!("tok_{}", random_hex(8));
            if !self.tokens.iter().any(|t| t.id == candidate) {
                break candidate;
            }
        };
        let meta = TokenMeta {
            id,
            name: name.to_string(),
            key_prefix: format!("{}...", &raw_key[..12]),
            key_hash,
            created_at: now_secs(),
            last_used_at: None,
        };
        self.tokens.push(meta.clone());
        Ok((TokenMetaPublic::from(&meta), raw_key))
    }

    /// [메모리 전용] 토큰 폐기. 찾을 없으면 Ok(false).
    /// 디스크 쓰기는 하지 않는다 — 핸들러가 락 밖에서 저장 + 실패 시 롤백.
    pub fn revoke(&mut self, id: &str) -> Result<bool, String> {
        if self.load_failed {
            return Err("token store load failed — revoke disabled (fail-closed)".into());
        }
        let before = self.tokens.len();
        self.tokens.retain(|t| t.id != id);
        Ok(self.tokens.len() != before)
    }

    /// [메모리 전용] 토큰 이름 변경. 찾을 없으면 Ok(false).
    /// 키(해시)는 절대 변경하지 않는다 — 표시 이름만.
    /// 디스크 쓰기는 하지 않는다 — 핸들러가 락 밖에서 저장 + 실패 시 롤백.
    pub fn rename(&mut self, id: &str, new_name: &str) -> Result<bool, String> {
        validate_token_name(new_name)?;
        if self.load_failed {
            return Err("token store load failed — rename disabled (fail-closed)".into());
        }
        if let Some(t) = self.tokens.iter_mut().find(|t| t.id == id) {
            t.name = new_name.to_string();
            return Ok(true);
        }
        Ok(false)
    }

    /// 키 검증 — 메모리 전용. 성공 시 `last_used_at`을 메모리에서 갱신만 하고
    /// 디스크에는 쓰지 않는다 (요청마다 디스크 I/O 금지).
    ///
    /// 반환: Ok(Some(메타 사본)) 통과 | Ok(None) 키 불일치 |
    ///       Err("load failed") fail-closed 상태 (호출측은 401 유지).
    pub fn verify(&mut self, key: &str) -> Result<Option<TokenMetaPublic>, &'static str> {
        if self.load_failed {
            return Err("load failed");
        }
        let key_hash = hash_key(key);
        if let Some(idx) = self.tokens.iter().position(|t| t.key_hash == key_hash) {
            self.tokens[idx].last_used_at = Some(now_secs());
            return Ok(Some(TokenMetaPublic::from(&self.tokens[idx])));
        }
        Ok(None)
    }

    /// 토큰 목록 조회 (해시 제외 DTO).
    pub fn list(&self) -> Result<Vec<TokenMetaPublic>, &'static str> {
        if self.load_failed {
            return Err("load failed");
        }
        Ok(self.tokens.iter().map(TokenMetaPublic::from).collect())
    }

    /// 현재 토큰 목록의 스냅샷 (저장/롤백용 — 락 밖 I/O 위해).
    pub fn snapshot(&self) -> Vec<TokenMeta> {
        self.tokens.clone()
    }

    /// 저장 실패 시 메모리 상태를 이전 스냅샷으로 되돌린다 (롤백).
    pub fn restore(&mut self, prev: Vec<TokenMeta>) {
        self.tokens = prev;
    }
}

/// 파일에서 로드 + 검증. 파일이 없으면 Ok(빈 벡터) (인증 비활성).
///
/// 검증 항목 (하나라도 실패하면 Err = fail-closed):
/// - JSON 파싱 및 `tokens` 배열 스키마
/// - 빈 파일 (손상 입력으로 취급)
/// - 각 항목의 id/key_hash 비어있지 않음
/// - id 중복 → 손상 대신 id 재발급으로 구제(blocker A: 옛 포맷의 엔트로피
///   결함이 원인이었으며 키(해시)는 유효함). key_hash 중복만 Corrupt 취급.
/// - 구제 건수(`rescued`)를 함께 반환한다 — 호출측(open)이 구제 상태를
///   즉시 파일에 영속화할지 판단하는 데 쓴다 (후속 1).
struct LoadedTokens {
    tokens: Vec<TokenMeta>,
    /// 로드 중 id가 재발급된 항목 수
    rescued: usize,
}

fn load_from(path: &Path) -> Result<LoadedTokens, LoadError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LoadedTokens {
                tokens: Vec::new(),
                rescued: 0,
            })
        }
        Err(e) => return Err(LoadError::Io(e)),
    };

    if raw.trim().is_empty() {
        return Err(LoadError::Corrupt("empty file".into()));
    }

    let mut file: TokenFile =
        serde_json::from_str(&raw).map_err(|e| LoadError::Corrupt(e.to_string()))?;

    let mut seen_ids = std::collections::HashSet::new();
    let mut seen_hashes = std::collections::HashSet::new();
    let mut rescued = 0usize;
    for i in 0..file.tokens.len() {
        let t = &file.tokens[i];
        if t.id.trim().is_empty() {
            return Err(LoadError::Corrupt(format!("token[{i}]: empty id")));
        }
        if t.key_hash.trim().is_empty() {
            return Err(LoadError::Corrupt(format!(
                "token[{i}] ({}): empty key_hash",
                t.id
            )));
        }
        // 후속 2 (PR #19): key_hash 중복 검사는 id rescue 분기보다 먼저 수행한다.
        // rescue 분기의 continue가 이 검사를 스킵하면 "중복 id + 중복 해시"나
        // "rescue된 항목의 해시가 다른 항목과 중복"인 파일이 정상 로드되어,
        // 한쪽을 revoke해도 같은 키가 살아남는다. 중복 해시는 id 중복 여부와
        // 무관하게 Corrupt(fail-closed)다.
        if !seen_hashes.insert(t.key_hash.clone()) {
            // key_hash 중복은 랜덤 키에서는 발생 불가 → 진짜 손상 취급.
            return Err(LoadError::Corrupt(format!(
                "token[{i}] ({}): duplicate key_hash",
                t.id
            )));
        }
        if !seen_ids.insert(t.id.clone()) {
            // blocker A 복구 경로: id 중복은 옛 포맷(키 접두어 파생)의 엔트로피
            // 결함에서 발생한 legitimate 데이터다. 해시가 멀쩡하면 키 자체는
            // 유효하므로, 조용히 전부 잠그는 것(fail-closed)보다 낫다 —
            // 중복 항목에 고유 id를 재발급해 키를 구제한다.
            // (후속 1: 재발급 id는 open()이 로드 직후 즉시 파일에 영속화한다.)
            let repaired = loop {
                let candidate = format!("tok_{}", random_hex(8));
                if seen_ids.insert(candidate.clone()) {
                    break candidate;
                }
            };
            warn!(
                old_id = %t.id,
                new_id = %repaired,
                index = i,
                "duplicate token id repaired on load — unique id re-issued, key preserved"
            );
            file.tokens[i].id = repaired;
            rescued += 1;
            continue;
        }
    }

    Ok(LoadedTokens {
        tokens: file.tokens,
        rescued,
    })
}

/// [원자적 저장] temp 파일(O_EXCL, 0600) → fsync → rename.
///
/// - 디렉토리는 0700으로 생성/보장.
/// - temp 파일은 create_new(O_EXCL)로 생성 — 기존 파일을 따라쓰지 않으며,
///   기존 tokens.json이 symlink라도 rename은 symlink 자체를 교체하므로
///   symlink 대상 파일에는 쓰지 않는다.
/// - 저장 실패 시 기존 파일은 그대로 (rename 전까지 무변경).
/// - 호출측은 이 함수를 TokenStore 락을 잡지 않은 상태에서 호출해야 한다.
pub fn save_to(path: &Path, tokens: &[TokenMeta]) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "tokens path has no parent".to_string())?;

    // 디렉토리 0700 보장
    match std::fs::create_dir_all(dir) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        Err(e) => return Err(format!("mkdir {}: {e}", dir.display())),
    }

    let file = TokenFile {
        tokens: tokens.to_vec(),
    };
    let json =
        serde_json::to_string_pretty(&file).map_err(|e| format!("serialize tokens: {e}"))?;

    // blocker B: tmp 파일명은 시도마다 pid+랜덤으로 유니크하게 만든다.
    // 고정 `tokens.json.tmp`는 동시 저장이 서로의 tmp를 삭제하며
    // rename ENOENT / 메모리-파일 불일치를 만들었다.

    // 대상 파일이 이미 존재하고 읽기 전용이면 덮어쓰기를 거부한다.
    // (rename만으로는 0400 파일 교체가 가능하므로, 명시적으로 실패시켜
    //  "조용히 교체"가 아니라 "큰 소리로 실패"하도록 한다 — blocker 5)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = std::fs::metadata(path) {
            if md.permissions().mode() & 0o222 == 0 {
                return Err(format!(
                    "{} is read-only — refusing to overwrite (fix permissions and retry)",
                    path.display()
                ));
            }
        }
    }

    // O_EXCL + 0600로 temp 파일 생성 (생성 시각부터 0600 — chmod 사후 처리 금지)
    // blocker B: 이름이 매 시도마다 유니크하므로 AlreadyExists는 랜덤 충돌로만
    // 발생한다. 남의 진행 중 tmp를 절대 삭제하지 않고, 새 이름으로만 재시도한다.
    let tmp;
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        let mut opened = None;
        for _ in 0..5 {
            let candidate = unique_tmp_path(path);
            match opts.open(&candidate) {
                Ok(f) => {
                    opened = Some((candidate, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("open tmp: {e}")),
            }
        }
        let (t, f) =
            opened.ok_or_else(|| "open tmp: random-name collision 5x — giving up".to_string())?;
        tmp = t;
        let mut w = std::io::BufWriter::new(f);
        w.write_all(json.as_bytes())
            .map_err(|e| format!("write tmp: {e}"))?;
        w.flush().map_err(|e| format!("flush tmp: {e}"))?;
        let f = w.into_inner().map_err(|e| format!("into_inner: {e}"))?;
        // 데이터 durable화
        f.sync_all().map_err(|e| format!("fsync tmp: {e}"))?;
    }

    // 원자적 교체
    std::fs::rename(&tmp, path).map_err(|e| format!("rename: {e}"))?;

    // 디렉토리 엔트리도 durable화 (rename 기록 보장)
    #[cfg(unix)]
    {
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }

    Ok(())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 저장 경로: ~/.config/mlx-dynamic-swapper/tokens.json
fn tokens_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("mlx-dynamic-swapper")
        .join("tokens.json")
}

/// 평문 키 → SHA-256 hex
fn hash_key(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// 무작위 API 키 생성 (sk-mlx-... 형식, 32바이트 hex)
fn generate_key() -> String {
    format!("sk-mlx-{}", random_hex(32))
}

/// n바이트 무작위 → 2n자 hex 문자열 (token id·tmp 파일명용, blocker A/B)
fn random_hex(n_bytes: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..n_bytes)
        .map(|_| format!("{:02x}", rng.gen::<u8>()))
        .collect()
}

/// 유니크 tmp 파일 경로: `tokens.json.<pid>.<rand8>.tmp` (blocker B)
///
/// pid + 랜덤 접미사 덕분에 동시 저장/동시 실행 인스턴스가 tmp 경로를 공유하지
/// 않는다. 남아돌 수 있는 옛 포맷 tmp(`tokens.json.tmp`)는 아무것도 건드리지
/// 않는다 — 다른 프로세스의 진행 중 tmp를 삭제하지 않기 위함.
fn unique_tmp_path(path: &Path) -> PathBuf {
    path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        random_hex(4)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// 고유한 임시 디렉토리를 만든다 (테스트 종료 후 정리).
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mlx-tokens-test-{}-{}-{}",
                tag,
                std::process::id(),
                now_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn now_nanos() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }

    fn write_file(path: &Path, content: &str) {
        std::fs::write(path, content).unwrap();
    }

    // -------------------------------------------------------------------------
    // blocker 4: 손상 입력 → fail-closed
    // -------------------------------------------------------------------------

    /// 손상 입력 4종이 모두 fail-closed로 감지되는지.
    /// (빈 파일은 "키 없음"이 아니라 손상으로 취급)
    #[test]
    fn test_corrupt_inputs_fail_closed() {
        let cases: Vec<(&str, &str)> = vec![
            ("garbage", "not json{{{"),
            ("wrong-type", "{\"tokens\":\"x\"}"),
            ("empty-file", ""),
            ("null-tokens", "{\"tokens\":null}"),
        ];
        for (tag, content) in cases {
            let dir = TempDir::new(tag);
            let path = dir.path().join("tokens.json");
            write_file(&path, content);
            let mut store = TokenStore::new_for_test(path);
            assert!(
                store.load_failed(),
                "input '{tag}' must be treated as corrupt (fail-closed)"
            );
            // fail-closed 상태에서는 관리 API도 거부
            assert!(store.list().is_err(), "list must fail when load failed");
            assert!(store.issue("x").is_err(), "issue must fail when load failed");
            assert!(store.revoke("any").is_err(), "revoke must fail when load failed");
            // 프록시 인증도 fail-closed: 어떤 키도 통과 불가
            assert!(store.verify("sk-mlx-anything").is_err());
        }
    }

    /// 파일이 없으면 빈 스토어 (인증 비활성 — 기존 동작 유지).
    #[test]
    fn test_missing_file_is_empty_store() {
        let dir = TempDir::new("missing");
        let path = dir.path().join("tokens.json");
        let store = TokenStore::new_for_test(path);
        assert!(!store.load_failed());
        assert!(!store.has_tokens());
        assert!(store.list().unwrap().is_empty());
    }

    /// id 중복 → 재발급으로 구제(blocker A) / key_hash 중복 / 빈 id / 빈 key_hash → 거부.
    #[test]
    fn test_duplicate_and_empty_validation() {
        let dir = TempDir::new("validate");
        let path = dir.path().join("tokens.json");

        // blocker A: id 중복은 손상이 아니라 id 재발급으로 구제된다
        // (해시가 멀쩡하면 키는 유효 — 조용한 fail-closed 강제는 거부).
        let dup_ids = r#"{"tokens":[
            {"id":"tok_a","name":"a","key_prefix":"sk-mlx-aaaa...","key_hash":"h1","created_at":1,"last_used_at":null},
            {"id":"tok_a","name":"b","key_prefix":"sk-mlx-bbbb...","key_hash":"h2","created_at":2,"last_used_at":null}
        ]}"#;
        write_file(&path, dup_ids);
        let store = TokenStore::new_for_test(path.clone());
        assert!(!store.load_failed(), "duplicate ids must be repaired, not rejected");
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2, "both tokens must be rescued");
        assert_ne!(list[0].id, list[1].id, "repaired ids must be unique");
        assert_eq!(list[0].id, "tok_a", "first occurrence keeps its id");

        let dup_hashes = r#"{"tokens":[
            {"id":"tok_a","name":"a","key_prefix":"sk-mlx-aaaa...","key_hash":"same","created_at":1,"last_used_at":null},
            {"id":"tok_b","name":"b","key_prefix":"sk-mlx-bbbb...","key_hash":"same","created_at":2,"last_used_at":null}
        ]}"#;
        write_file(&path, dup_hashes);
        assert!(TokenStore::new_for_test(path.clone()).load_failed(), "duplicate key_hashes must be rejected");

        let empty_id = r#"{"tokens":[
            {"id":"","name":"a","key_prefix":"sk-mlx-aaaa...","key_hash":"h1","created_at":1,"last_used_at":null}
        ]}"#;
        write_file(&path, empty_id);
        assert!(TokenStore::new_for_test(path.clone()).load_failed(), "empty id must be rejected");

        let empty_hash = r#"{"tokens":[
            {"id":"tok_a","name":"a","key_prefix":"sk-mlx-aaaa...","key_hash":"","created_at":1,"last_used_at":null}
        ]}"#;
        write_file(&path, empty_hash);
        assert!(TokenStore::new_for_test(path.clone()).load_failed(), "empty key_hash must be rejected");
    }

    /// 정상 파일은 로드되고 발급/검증/폐기가 동작한다.
    #[test]
    fn test_issue_verify_revoke_roundtrip() {
        let dir = TempDir::new("roundtrip");
        let path = dir.path().join("tokens.json");
        let mut store = TokenStore::new_for_test(path.clone());

        let (meta, plain) = store.issue("test-key").unwrap();
        assert!(plain.starts_with("sk-mlx-"));
        assert!(meta.key_prefix.starts_with(&plain[..12]));
        // issue는 메모리 전용 — 파일을 아직 쓰지 않았으므로 없음
        assert!(!path.exists());

        // 스냅샷을 락 밖(여기서) 저장 — 핸들러와 동일한 패턴
        save_to(&path, &store.snapshot()).unwrap();
        assert!(path.exists());

        // 재시작 시뮬레이션: 파일에서 로드 → 검증 통과
        let mut store2 = TokenStore::new_for_test(path.clone());
        assert!(!store2.load_failed());
        assert!(store2.has_tokens());
        assert!(store2.verify(&plain).unwrap().is_some(), "issued key must verify after reload");
        assert!(store2.verify("sk-mlx-wrong").unwrap().is_none());

        // 폐기 + 저장 → 재시작 후 사라짐
        assert!(store2.revoke(&meta.id).unwrap());
        save_to(&path, &store2.snapshot()).unwrap();
        let store3 = TokenStore::new_for_test(path);
        assert!(store3.list().unwrap().is_empty());
    }

    // -------------------------------------------------------------------------
    // blocker 5: 원자적 저장 / 권한 / 읽기 전용 거부 / mtime 안정성
    // -------------------------------------------------------------------------

    /// 저장된 파일·디렉토리 권한이 생성 시점부터 0600/0700인지.
    #[test]
    fn test_save_permissions() {
        let dir = TempDir::new("perms");
        let sub = dir.path().join("nested").join("config");
        let path = sub.join("tokens.json");
        let mut store = TokenStore::new_for_test(path.clone());
        store.issue("p").unwrap();
        save_to(&path, &store.snapshot()).unwrap();

        #[cfg(unix)]
        {
            let fmode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(fmode & 0o777, 0o600, "tokens.json must be 0600, got {:o}", fmode & 0o777);
            let dmode = std::fs::metadata(&sub).unwrap().permissions().mode();
            assert_eq!(dmode & 0o777, 0o700, "config dir must be 0700, got {:o}", dmode & 0o777);
        }
    }

    /// 읽기 전용(0400) 파일은 저장을 거부하고 기존 파일은 그대로인지.
    /// 저장 실패 후 재시작하면 메모리 변경 전 상태로 일관되게 복원된다.
    #[test]
    fn test_readonly_file_rejects_save() {
        let dir = TempDir::new("readonly");
        let path = dir.path().join("tokens.json");
        let mut store = TokenStore::new_for_test(path.clone());
        let (meta, plain) = store.issue("first").unwrap();
        save_to(&path, &store.snapshot()).unwrap();
        let prev = store.snapshot(); // 롤백 기준 (키 1개 상태)

        // 파일을 읽기 전용으로 만든다
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

        // 두 번째 키 발급(메모리) → 저장은 실패해야 함
        let (_meta2, _plain2) = store.issue("second").unwrap();
        let err = save_to(&path, &store.snapshot()).unwrap_err();
        assert!(err.contains("read-only"), "save must refuse read-only file, got: {err}");

        // 핸들러와 동일한 롤백: 메모리를 이전 스냅샷으로 되돌림
        store.restore(prev);

        // 파일은 여전히 1개 키만 포함 — 재시작하면 일관된 상태
        let mut store2 = TokenStore::new_for_test(path.clone());
        assert!(!store2.load_failed());
        let list = store2.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, meta.id);
        assert!(store2.verify(&plain).unwrap().is_some());

        // 테스트 정리용 권한 복원
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// 인증(verify)은 디스크에 쓰지 않는다 — mtime이 변하지 않아야 함.
    #[test]
    fn test_verify_does_not_touch_disk() {
        let dir = TempDir::new("mtime");
        let path = dir.path().join("tokens.json");
        let mut store = TokenStore::new_for_test(path.clone());
        let (_meta, plain) = store.issue("m").unwrap();
        save_to(&path, &store.snapshot()).unwrap();

        let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();

        // 여러 번 verify해도 mtime 불변 (last_used_at는 메모리 전용)
        for _ in 0..5 {
            assert!(store.verify(&plain).unwrap().is_some());
        }
        let mtime_after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(mtime_before, mtime_after, "verify must not write to disk");

        // 메모리에서의 last_used_at만 갱신됨
        let list = store.list().unwrap();
        assert!(list[0].last_used_at.is_some());
    }

    /// 옛 포맷 stale tmp(`tokens.json.tmp`)가 남아 있어도 저장은 성공하고,
    /// 남의 파일을 임의 삭제하지 않는다 (blocker B: 유니크 tmp 이름 정책).
    #[test]
    fn test_save_ignores_stale_tmp() {
        let dir = TempDir::new("stale-tmp");
        let path = dir.path().join("tokens.json");
        let tmp = path.with_extension("json.tmp");
        write_file(&tmp, "stale garbage");
        let mut store = TokenStore::new_for_test(path.clone());
        store.issue("s").unwrap();
        save_to(&path, &store.snapshot()).unwrap();
        assert!(path.exists());
        // 유니크 이름 저장이므로 stale tmp는 삭제 대상이 아니다 — 그대로 남는다.
        assert!(tmp.exists(), "stale tmp must be left untouched (not ours to delete)");
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "stale garbage");
    }

    // -------------------------------------------------------------------------
    // blocker A: id 엔트로피 / blocker B: 동시 저장
    // -------------------------------------------------------------------------

    /// 50회 연속 발급 → id가 모두 고유하고, 키와 무관한 64bit 엔트로피 형식인지.
    /// (옛 포맷은 `sk-mlx-` 접두어 때문에 고유흐도가 16개뿐이었다)
    #[test]
    fn test_issue_ids_unique_50() {
        let dir = TempDir::new("id-entropy");
        let path = dir.path().join("tokens.json");
        let mut store = TokenStore::new_for_test(path.clone());

        let mut ids = std::collections::HashSet::new();
        let mut plains = Vec::new();
        for i in 0..50 {
            let (meta, plain) = store.issue(&format!("k{i}")).unwrap();
            assert!(ids.insert(meta.id.clone()), "id collision at issue #{i}: {}", meta.id);
            // 형식: tok_ + 16자 hex (8바이트 랜덤)
            let suffix = meta.id.strip_prefix("tok_").unwrap();
            assert_eq!(suffix.len(), 16, "id suffix must be 8 bytes of hex");
            assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()), "id suffix must be hex");
            plains.push(plain);
        }
        assert_eq!(ids.len(), 50);

        // 저장 → 재시작 → 50개 모두 인증 통과 (revoke 강제가 없어야 함)
        save_to(&path, &store.snapshot()).unwrap();
        let store2 = TokenStore::new_for_test(path);
        assert!(!store2.load_failed());
        assert_eq!(store2.list().unwrap().len(), 50);
    }

    /// 중복 id 파일을 로드해도 키(해시)가 구제되는지 — 재시작 후에도
    /// 원본 키로 인증이 통과해야 한다 (blocker A 복구 경로).
    #[test]
    fn test_duplicate_id_load_rescues_keys() {
        let dir = TempDir::new("dup-rescue");
        let path = dir.path().join("tokens.json");
        // 같은 id, 다른 해시 2개 (옛 버그가 만든 파일을 시뮬레이션)
        write_file(
            &path,
            r#"{"tokens":[
                {"id":"tok_sk-mlx-6","name":"a","key_prefix":"sk-mlx-aaaa...","key_hash":"h1","created_at":1,"last_used_at":null},
                {"id":"tok_sk-mlx-6","name":"b","key_prefix":"sk-mlx-bbbb...","key_hash":"h2","created_at":2,"last_used_at":null}
            ]}"#,
        );
        let mut store = TokenStore::new_for_test(path.clone());
        assert!(!store.load_failed(), "duplicate ids must not lock the store");
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_ne!(list[0].id, list[1].id);
        // 구제 시 키 해시가 보존되는지 간접 확인: key_prefix는 서로 다르고,
        // revoke가 두 항목을 정확히 구분한다.
        assert_ne!(list[0].key_prefix, list[1].key_prefix);

        // 구제된 id로 revoke가 정확히 1개만 지우는지 (중복 id-era 강제 버그 재현 방지)
        assert!(store.revoke(&list[1].id).unwrap());
        assert_eq!(store.list().unwrap().len(), 1);
    }

    /// 후속 1 (PR #19): rescue된 id가 로드 시점에 파일에 영속되어,
    /// 저장 없이 재시작해도 id가 동일하게 유지되고 키가 전부 인증된다.
    #[test]
    fn test_rescued_ids_persist_across_restart() {
        let dir = TempDir::new("rescue-persist");
        let path = dir.path().join("tokens.json");
        let keys = ["sk-mlx-key-one", "sk-mlx-key-two", "sk-mlx-key-three"];
        let tokens: Vec<TokenMeta> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| TokenMeta {
                id: "tok_sk-mlx-6".to_string(), // 옛 포맷이 만든 중복 id
                name: format!("k{i}"),
                key_prefix: format!("{}...", &k[..12]),
                key_hash: hash_key(k),
                created_at: 1,
                last_used_at: None,
            })
            .collect();
        write_file(
            &path,
            &serde_json::to_string(&TokenFile { tokens }).unwrap(),
        );

        // 첫 기동: rescue + 즉시 영속화
        let mut store = TokenStore::new_for_test(path.clone());
        assert!(!store.load_failed());
        let ids_first: Vec<String> = store.list().unwrap().iter().map(|t| t.id.clone()).collect();
        assert_eq!(ids_first.len(), 3);
        let unique: std::collections::HashSet<_> = ids_first.iter().collect();
        assert_eq!(unique.len(), 3, "rescued ids must be unique");
        for k in keys {
            assert!(store.verify(k).unwrap().is_some(), "rescued key must verify");
        }

        // 파일 안 id도 이미 중복이 없어야 한다 (다음 issue/revoke를 기다리지 않음)
        let on_disk: TokenFile =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let disk_ids: Vec<String> = on_disk.tokens.iter().map(|t| t.id.clone()).collect();
        assert_eq!(disk_ids, ids_first, "rescued ids must be persisted at load");

        // 저장 없이 재시작 → id 동일 유지, 키 전부 인증
        let mut store2 = TokenStore::new_for_test(path.clone());
        assert!(!store2.load_failed());
        let ids_second: Vec<String> =
            store2.list().unwrap().iter().map(|t| t.id.clone()).collect();
        assert_eq!(ids_first, ids_second, "ids must be stable across restart");
        for k in keys {
            assert!(store2.verify(k).unwrap().is_some());
        }
    }

    /// 후속 1 (PR #19): 읽기 전용 파일 + 중복 id → 영속화에 실패해도
    /// fail-closed로 잠그지 않고 메모리 구제 상태로 동작한다.
    /// 구제 키 인증 통과, 신규 발급 저장은 거부되고 롤백 후 일관성 유지.
    #[test]
    fn test_rescue_readonly_file_keeps_working() {
        let dir = TempDir::new("rescue-readonly");
        let path = dir.path().join("tokens.json");
        let keys = ["sk-mlx-key-one", "sk-mlx-key-two"];
        let tokens: Vec<TokenMeta> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| TokenMeta {
                id: "tok_sk-mlx-6".to_string(),
                name: format!("k{i}"),
                key_prefix: format!("{}...", &k[..12]),
                key_hash: hash_key(k),
                created_at: 1,
                last_used_at: None,
            })
            .collect();
        let original = serde_json::to_string(&TokenFile { tokens }).unwrap();
        write_file(&path, &original);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

        // 기동 성공 (영속화 실패가 fail-closed로 이어지면 안 됨)
        let mut store = TokenStore::new_for_test(path.clone());
        assert!(!store.load_failed(), "rescue persist failure must not lock the store");
        assert_eq!(store.list().unwrap().len(), 2);
        for k in keys {
            assert!(store.verify(k).unwrap().is_some(), "rescued key must verify");
        }
        // 파일은 무변경 (중복 id 그대로 — 덮어쓰지 못했으므로)
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        // 신규 발급: 메모리 변경 → 저장 실패(읽기 전용) → 핸들러와 동일하게 롤백
        let prev = store.snapshot();
        let (_meta, _plain) = store.issue("new").unwrap();
        let err = save_to(&path, &store.snapshot()).unwrap_err();
        assert!(err.contains("read-only"), "issue save must be refused, got: {err}");
        store.restore(prev);

        // 롤백 후 구제 키 일관성 유지 (부활/소실 없음)
        assert_eq!(store.list().unwrap().len(), 2);
        for k in keys {
            assert!(store.verify(k).unwrap().is_some());
        }

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// 후속 2 (PR #19): 중복 id와 겹쳐도 중복 key_hash 검사가 스킵되지 않는다.
    /// 중복 해시는 id 중복 여부와 무관하게 Corrupt(fail-closed)다.
    #[test]
    fn test_duplicate_hash_with_duplicate_id_fails_closed() {
        fn meta(id: &str, hash: &str) -> TokenMeta {
            TokenMeta {
                id: id.to_string(),
                name: "n".to_string(),
                key_prefix: "sk-mlx-aaaa...".to_string(),
                key_hash: hash.to_string(),
                created_at: 1,
                last_used_at: None,
            }
        }
        let cases: Vec<(&str, Vec<TokenMeta>)> = vec![
            // 중복 id + 중복 해시 (rescue 분기가 해시 검사를 스킵하던 케이스)
            (
                "dup-id-dup-hash",
                vec![meta("tok_a", "same"), meta("tok_a", "same")],
            ),
            // rescue된 항목의 해시가 세 번째 항목과 중복
            (
                "rescued-hash-dup-third",
                vec![
                    meta("tok_a", "h1"),
                    meta("tok_a", "h2"),
                    meta("tok_b", "h2"),
                ],
            ),
            // 세 번째 항목의 id가 중복이면서 해시가 첫 항목과 중복
            (
                "third-dup-id-dup-hash",
                vec![
                    meta("tok_a", "h1"),
                    meta("tok_b", "h2"),
                    meta("tok_b", "h1"),
                ],
            ),
        ];
        for (tag, tokens) in cases {
            let dir = TempDir::new(tag);
            let path = dir.path().join("tokens.json");
            write_file(
                &path,
                &serde_json::to_string(&TokenFile { tokens }).unwrap(),
            );
            let mut store = TokenStore::new_for_test(path);
            assert!(
                store.load_failed(),
                "case '{tag}': duplicate key_hash must fail closed regardless of duplicate ids"
            );
            assert!(store.list().is_err(), "case '{tag}': list must fail (500)");
            assert!(
                store.verify("sk-mlx-anything").is_err(),
                "case '{tag}': verify must fail closed (401)"
            );
        }

        // 대조군: 중복 id만 있고 해시가 전부 다르면 기존대로 rescue되어 정상 동작
        let dir = TempDir::new("dup-id-only-ok");
        let path = dir.path().join("tokens.json");
        write_file(
            &path,
            &serde_json::to_string(&TokenFile {
                tokens: vec![meta("tok_a", "h1"), meta("tok_a", "h2")],
            })
            .unwrap(),
        );
        let store = TokenStore::new_for_test(path);
        assert!(!store.load_failed(), "duplicate ids alone must still be rescued");
        assert_eq!(store.list().unwrap().len(), 2);
    }

    /// 동시 저장 부하: 16개 스레드가 동시에 issue+save_to → 전부 성공하고,
    /// 최종 파일은 유효한 JSON이며 tmp가 서로를 지우지 않는다 (blocker B).
    #[test]
    fn test_concurrent_save_to() {
        let dir = TempDir::new("concurrent-save");
        let path = dir.path().join("tokens.json");
        let path = std::sync::Arc::new(path);

        let mut handles = Vec::new();
        for t in 0..16 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                let mut store = TokenStore::new_for_test(path.to_path_buf());
                store.issue(&format!("t{t}")).unwrap();
                save_to(&path, &store.snapshot())
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for (i, r) in results.iter().enumerate() {
            assert!(r.is_ok(), "concurrent save #{i} failed: {:?}", r);
        }

        // 최종 파일은 유효 JSON
        let content = std::fs::read_to_string(&*path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert!(v["tokens"].is_array());

        // 고정 tmp(`tokens.json.tmp`)을 쓰지 않는지: 생성되지 않아야 함
        assert!(!path.with_extension("json.tmp").exists());
    }
}
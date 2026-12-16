//! OTA 升级 — 纯逻辑层 (host 单测)
//!
//! 三块:
//! 1. **清单解析**: 协议 (对齐 C++ ota.cc) POST http://<server>:8003/xiaozhi/ota/
//!    返回 `{"firmware":{"version":"1.2.3","url":"http://..."},"activation":{...},`
//!    `"server_time":{...},"websocket":{...}}`; `parse_manifest` 取固件字段及可选的
//!    force/server_time/websocket, `compare_versions` 语义化比较,
//!    `validate_image_header` 校验 e9 镜像头 (magic + app_desc → 版本)。
//! 2. **otadata 选择条目**: `OtaDataEntry` (32B, 对齐 IDF `esp_ota_select_entry_t`)
//!    的编解码 + `ota_select_crc` (reflected CRC-32, init 0, xorout 0xFFFFFFFF) +
//!    `active_seq`/`active_slot`/`next_write` (双 app 乒乓切换 + 回滚保留)。
//!    供固件烧写新镜像后写 otadata 分区, 二级 bootloader 据此选活动槽。
//! 3. **失败计数记录**: `encode_failure_record`/`decode_failure_record`
//!    (40B, NVS 0xC000: magic + 版本串 32B + count + 0xFF 尾部)。

/// OTA 清单 — 固件更新信息 + 可选服务端时间/WebSocket 配置
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtaManifest<'a> {
    pub version: &'a str,
    pub url: &'a str,
    /// 可选镜像 SHA-256 (服务端支持时下发; 兼容 `sha256` / `hash` 两种键)
    pub sha256: Option<&'a str>,
    /// `firmware.force == 1`: 强制升级 (字段缺失或为 0 → false)
    pub force: bool,
    /// `server_time` 对象 (缺失 → None, 不影响清单其余字段)
    pub server_time: Option<ServerTime>,
    /// `websocket` 对象 (缺失/不完整 → None, 不影响清单其余字段)
    pub websocket: Option<WebsocketConfig<'a>>,
}

/// 兼容旧名 (原 `parse_manifest` 返回类型)
pub type UpdateInfo<'a> = OtaManifest<'a>;

/// 服务端时间 (对齐 C++ ota.cc `server_time` 对象)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerTime {
    /// 原始 Unix 毫秒时间戳 (UTC 基准)
    pub timestamp_ms: u64,
    /// 时区偏移 (分钟, 可为负; 东八区 = 480)
    pub timezone_offset_min: i32,
}

impl ServerTime {
    /// 本地时间 (Unix 毫秒): `timestamp_ms + timezone_offset_min * 60_000`
    ///
    /// 对齐 C++ `ota.cc` 的 `ts += timezone_offset * 60 * 1000` 后再
    /// `settimeofday` 的语义。用 `i64` 避免负偏移/极端时间戳溢出,
    /// 时间戳超出 `i64` 时饱和到 `i64::MAX`。
    pub fn epoch_ms(&self) -> i64 {
        i64::try_from(self.timestamp_ms)
            .unwrap_or(i64::MAX)
            .saturating_add(i64::from(self.timezone_offset_min) * 60_000)
    }
}

/// 服务端下发的 WebSocket 连接参数
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebsocketConfig<'a> {
    pub url: &'a str,
    /// 缺 token 时为 `""` (对齐 C++: 只是不加 Authorization 头)
    pub token: &'a str,
    /// 协议版本; 缺失/非法/0 时默认 1 (C++ `if (version != 0)`)
    pub version: u8,
}

/// 找到对象成员 `"key":` 的值起点 (冒号后, 跳过空白)
///
/// 只在根对象 (`depth == 1`) 的成员位置匹配, 并在扫描时跳过完整字符串字面量
/// (含 `\"` 转义), 避免把字符串值里的 `\"key\":` 文本或嵌套对象中的同名键
/// 误当成清单顶层字段。`json` 必须从根对象的 `{` 开始。
fn value_pos(json: &str, key: &str) -> Option<usize> {
    let bytes = json.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let end = string_end(bytes, i + 1)?;
                if let Some(pos) = key_value_pos(bytes, key, i, depth, end) {
                    return Some(pos);
                }
                i = end + 1;
            },
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            },
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            },
            _ => i += 1,
        }
    }
    None
}

/// 字符串字面量闭合引号下标 (从 `start` 开始, 跳过 `\"` 转义); 未闭合 → None
fn string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start;
    let mut esc = false;
    while j < bytes.len() {
        if esc {
            esc = false;
        } else if bytes[j] == b'\\' {
            esc = true;
        } else if bytes[j] == b'"' {
            return Some(j);
        }
        j += 1;
    }
    None
}

/// 若 `quote..end` 是根对象的成员键 `key`, 返回值起点 (冒号后)
fn key_value_pos(bytes: &[u8], key: &str, quote: usize, depth: usize, end: usize) -> Option<usize> {
    if depth != 1 || &bytes[quote + 1..end] != key.as_bytes() || !is_member_key(bytes, quote) {
        return None;
    }
    let k = skip_ws(bytes, end + 1);
    if k < bytes.len() && bytes[k] == b':' {
        Some(skip_ws(bytes, k + 1))
    } else {
        None
    }
}

/// 跳过空白, 返回下一个非空白字符下标
fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// 键名前必须是 `{` 或 `,` (中间允许空白), 排除值内文本
fn is_member_key(bytes: &[u8], quote: usize) -> bool {
    let mut i = quote;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            b'{' | b',' => return true,
            _ => return false,
        }
    }
    false
}

/// 取根对象成员 `"key": { ... }` 的窗口 (含大括号), 正确处理字符串内 `{}`/转义
fn object_window<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let start = value_pos(body, key)?;
    let rest = &body[start..];
    if !rest.starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (i, &b) in rest.as_bytes().iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[..=i]);
                }
            },
            _ => {},
        }
    }
    None
}

/// 取窗口内字符串成员 (值保留原样, 不解转义; 与 `server_msg::field` 一致)
fn str_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let rest = &json[value_pos(json, key)?..];
    let body = rest.strip_prefix('"')?;
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut esc = false;
    while i < bytes.len() {
        if esc {
            esc = false;
        } else if bytes[i] == b'\\' {
            esc = true;
        } else if bytes[i] == b'"' {
            return Some(&body[..i]);
        }
        i += 1;
    }
    None
}

/// 把 JSON 字符串值反转义后写入定长缓冲
///
/// 支持 `\" \\ \/ \b \f \n \r \t \uXXXX`; 代理对/非法转义/容量不足返回
/// None。大多数服务端 (Python `json.dumps`) 不转义 `/`, 但 PHP 默认会输出
/// `ws:\/\/...`, 不解转义会让 URL 匹配失败并静默回退默认服务器。
pub fn unescape_json<const N: usize>(src: &str, out: &mut heapless::String<N>) -> Option<()> {
    out.clear();
    let mut it = src.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c).ok()?;
            continue;
        }
        let e = it.next()?;
        let ch = match e {
            '"' => '"',
            '\\' => '\\',
            '/' => '/',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => {
                let mut v = 0u32;
                for _ in 0..4 {
                    v = v.checked_mul(16)?.checked_add(it.next()?.to_digit(16)?)?;
                }
                // 代理对不在清单字段范围内, from_u32 对孤立代理返回 None
                char::from_u32(v)?
            },
            _ => return None,
        };
        out.push(ch).ok()?;
    }
    Some(())
}

/// 取窗口内数字成员 (返回数字字面量)
///
/// 只接受十进制整数或小数 (`-` 允许, `+` 拒绝); `1e2`/`1.7e12` 这类指数形式
/// 返回 None, 避免把指数误截断成尾数 (1e2 不能读成 1)。
fn num_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let rest = &json[value_pos(json, key)?..];
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
    }
    let digits = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == digits {
        return None;
    }
    // 小数部分: 保留字面量, 是否接受由 parse_whole 判定
    if i < bytes.len() && bytes[i] == b'.' {
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > i + 1 {
            i = j;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        return None;
    }
    Some(&rest[..i])
}

/// 解析“整数值”数字: 允许 `1`/`1.0`/`-2`, 拒绝 `1.5`/`1e2` (失败 → None)
fn parse_whole<T: core::str::FromStr>(v: &str) -> Option<T> {
    let mut parts = v.splitn(2, '.');
    let int = parts.next()?;
    if let Some(frac) = parts.next()
        && !frac.bytes().all(|b| b == b'0')
    {
        return None;
    }
    int.parse().ok()
}

fn parse_server_time(body: &str) -> Option<ServerTime> {
    let window = object_window(body, "server_time")?;
    // timestamp 是毫秒 (u64), 缺失/负数/溢出/非整数 → 整个 server_time 视为缺失
    let timestamp_ms = num_field(window, "timestamp").and_then(parse_whole::<u64>)?;
    // 时区缺失 (或非数字) 按 0 处理, 对齐 C++ (不应用偏移)
    let timezone_offset_min = num_field(window, "timezone_offset")
        .and_then(parse_whole::<i32>)
        .unwrap_or(0);
    Some(ServerTime {
        timestamp_ms,
        timezone_offset_min,
    })
}

fn parse_websocket(body: &str) -> Option<WebsocketConfig<'_>> {
    let window = object_window(body, "websocket")?;
    Some(WebsocketConfig {
        // 缺 url 视为没有可用配置; 缺 token 仍可连接 (C++ 只是不加 Authorization)
        url: str_field(window, "url")?,
        token: str_field(window, "token").unwrap_or(""),
        // C++: version != 0 才覆盖默认; 缺失/0/非法 → 1
        version: num_field(window, "version")
            .and_then(parse_whole::<u8>)
            .filter(|&v| v != 0)
            .unwrap_or(1),
    })
}

/// 解析 OTA 清单, 提取 firmware.version/url/可选 sha256/force 及
/// 可选的 server_time / websocket (缺失返回 None, 不使整体解析失败)
///
/// 对齐 C++: `firmware`/`server_time`/`websocket` 三块独立解析。若响应没有
/// `firmware` (例如仅下发校时/WS 参数), 返回 `version == "" && url == ""` 的
/// 清单, 下游按空版本判定无更新; 若 `firmware` 存在但缺 `url` 或 `version`,
/// 只丢弃 firmware 这一段 (仍按空版本处理), 不丢弃已解析的 server_time /
/// websocket 等字段。若各段都没有有效内容则返回 None。
pub fn parse_manifest(body: &str) -> Option<OtaManifest<'_>> {
    let server_time = parse_server_time(body);
    let websocket = parse_websocket(body);
    let firmware = object_window(body, "firmware").and_then(|window| {
        let version = str_field(window, "version")?;
        let url = str_field(window, "url")?;
        let sha256 = str_field(window, "sha256").or_else(|| str_field(window, "hash"));
        // 对齐 C++: 只有数值 1 才算强制 (字符串 "1"/1.5 都不算)
        let force = matches!(
            num_field(window, "force").and_then(parse_whole::<i64>),
            Some(1)
        );
        Some((version, url, sha256, force))
    });
    match firmware {
        Some((version, url, sha256, force)) => Some(OtaManifest {
            version,
            url,
            sha256,
            force,
            server_time,
            websocket,
        }),
        None => {
            let has_sections = server_time.is_some() || websocket.is_some();
            if has_sections || object_window(body, "firmware").is_some() {
                Some(OtaManifest {
                    version: "",
                    url: "",
                    sha256: None,
                    force: false,
                    server_time,
                    websocket,
                })
            } else {
                None
            }
        },
    }
}

/// 解析激活码字段 (C++ 返回的 activation.code, 设备端目前仅日志)
pub fn parse_activation_code(body: &str) -> Option<&str> {
    str_field(object_window(body, "activation")?, "code")
}

/// OTA 清单下发的 MQTT 网关配置 (存在时设备改走 MQTT+UDP 传输)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MqttConfig<'a> {
    /// `host:port` (网关同时是 MQTT broker 与 UDP 服务端)
    pub endpoint: &'a str,
    /// `GID_<model>@@@<mac>@@@<uuid>`
    pub client_id: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub publish_topic: &'a str,
    pub subscribe_topic: &'a str,
}

/// 解析 OTA 清单中的 `mqtt` 对象; 未配置网关时返回 None (继续走 WebSocket)
pub fn parse_mqtt_config(body: &str) -> Option<MqttConfig<'_>> {
    let window = object_window(body, "mqtt")?;
    Some(MqttConfig {
        endpoint: str_field(window, "endpoint")?,
        client_id: str_field(window, "client_id")?,
        username: str_field(window, "username")?,
        password: str_field(window, "password").unwrap_or(""),
        publish_topic: str_field(window, "publish_topic")?,
        subscribe_topic: str_field(window, "subscribe_topic")?,
    })
}

// ===== OTA 失败计数记录 (NVS 0xC000, 40B) =====
//
// 布局: magic u32 LE @0..4 | 版本串 32B @4..36 (先填 0 再按 UTF-8 边界截断,
// 最多 31B, 尾部恒为 0) | count u8 @36 | 擦除态 0xFF @37..40。
// count == 0 或 0xFF 视为无记录 (未写入/擦除态); magic 不符返回 None。

/// 失败计数记录魔数 `'XOTA'` (小端 u32)
pub const FAILURE_RECORD_MAGIC: u32 = 0x4154_4F58;
/// 失败计数记录总长度 (NVS 0xC000 写入 40B)
pub const FAILURE_RECORD_SIZE: usize = 40;
/// 版本串槽位长度 (32B, 含 NUL)
pub const FAILURE_RECORD_VERSION_LEN: usize = 32;

/// 编码 OTA 失败计数记录为 40B (保持现有 NVS 0xC000 字节布局)
///
/// 版本串写入 32B 槽 (先填 0), 最多取 31B 且不切断 UTF-8 多字节字符。
/// `count` 为 0 或 0xFF 时记录会被 [`decode_failure_record`] 视为无效。
pub fn encode_failure_record(version: &str, count: u8) -> [u8; FAILURE_RECORD_SIZE] {
    let mut buf = [0xFFu8; FAILURE_RECORD_SIZE];
    buf[0..4].copy_from_slice(&FAILURE_RECORD_MAGIC.to_le_bytes());
    let mut n = version.len().min(FAILURE_RECORD_VERSION_LEN - 1);
    while n > 0 && !version.is_char_boundary(n) {
        n -= 1;
    }
    buf[4..4 + FAILURE_RECORD_VERSION_LEN].fill(0);
    buf[4..4 + n].copy_from_slice(&version.as_bytes()[..n]);
    buf[36] = count;
    buf
}

/// 解码 40B OTA 失败计数记录
///
/// magic 不符 / count 为 0 或 0xFF / 版本串非 UTF-8 → None。
/// 版本槽尾部可能残留擦除态 0xFF (旧记录只写 40B), 需先按 0/0xFF 截断
/// 再做 UTF-8 校验。
pub fn decode_failure_record(
    buf: &[u8; FAILURE_RECORD_SIZE],
) -> Option<(heapless::String<32>, u8)> {
    let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if magic != FAILURE_RECORD_MAGIC {
        return None;
    }
    let count = buf[36];
    if count == 0 || count == 0xFF {
        return None;
    }
    let ver_bytes = &buf[4..4 + FAILURE_RECORD_VERSION_LEN];
    let end = ver_bytes
        .iter()
        .position(|&b| b == 0 || b == 0xFF)
        .unwrap_or(FAILURE_RECORD_VERSION_LEN);
    let ver = core::str::from_utf8(&ver_bytes[..end]).ok()?;
    let mut s = heapless::String::<32>::new();
    s.push_str(ver).ok()?;
    Some((s, count))
}

// e9 固件镜像头校验 (纯逻辑, host 单测)
//
// 布局 (对齐 espflash / ESP-IDF 二级 bootloader 镜像, 已用真机镜像逐字节核对):
// - ImageHeader 24B: magic@0 (0xE9), segment_count@1, flash_mode@2,
//   flash_config@3, entry@4, ...
// - 首个 SegmentHeader 8B @24 (addr + length)
// - AppDescriptor @32: magic_word (0xABCD5432) @32, version (32B) @48,
//   project_name (32B) @80
const E9_MAGIC: u8 = 0xE9;
const APP_DESC_MAGIC: u32 = 0xABCD5432;
const DESC_VERSION_OFF: usize = 48; // 32 (descriptor 起点) + 16 (magic+secver+reserv1)
const DESC_NAME_OFF: usize = 80; // 32 + 16 + 32 (version 之后)
const DESC_STR_LEN: usize = 32;

/// 镜像头解析结果 (NUL 终止, 取到第一个 NUL 为止)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo<'a> {
    /// 应用版本 (如 "0.1.0")
    pub version: &'a str,
    /// 项目名 (如 "xiaozhi-s3")
    pub project_name: &'a str,
}

/// 校验 e9 固件镜像头并提取版本/项目名
///
/// 需要前 80 字节 (version 字段完整)。`None` 表示不是有效镜像: 长度不足 /
/// magic 不是 0xE9 / app_desc magic 不符。供下载后先验证再烧写 (防坏固件)。
pub fn validate_image_header(img: &[u8]) -> Option<ImageInfo<'_>> {
    if img.len() < DESC_NAME_OFF + DESC_STR_LEN {
        return None;
    }
    if img[0] != E9_MAGIC {
        return None;
    }
    let magic = u32::from_le_bytes([img[32], img[33], img[34], img[35]]);
    if magic != APP_DESC_MAGIC {
        return None;
    }
    Some(ImageInfo {
        version: read_cstr(&img[DESC_VERSION_OFF..DESC_VERSION_OFF + DESC_STR_LEN]),
        project_name: read_cstr(&img[DESC_NAME_OFF..DESC_NAME_OFF + DESC_STR_LEN]),
    })
}

/// 取 C 字符串 (到第一个 NUL; 非 UTF-8 返回空串, 不 panic)
fn read_cstr(buf: &[u8]) -> &str {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    core::str::from_utf8(&buf[..end]).unwrap_or("")
}

/// 语义化版本比较 (点分十进制, 各段按数值比; 段数不足按 0 补齐)
///
/// 返回 Ordering: `a` 相对 `b` 的大小。非数字段按 0 处理。
pub fn compare_versions(a: &str, b: &str) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    let mut sa = a.split('.');
    let mut sb = b.split('.');
    loop {
        match (sa.next(), sb.next()) {
            (None, None) => return Ordering::Equal,
            (x, y) => {
                let xa = x.map(parse_num).unwrap_or(0);
                let xb = y.map(parse_num).unwrap_or(0);
                match xa.cmp(&xb) {
                    Ordering::Equal => continue,
                    other => return other,
                }
            },
        }
    }
}

fn parse_num(s: &str) -> u64 {
    // 去掉可能的非数字后缀 (如 "3-beta")
    let digits: &str = s.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("0");
    digits.parse().unwrap_or(0)
}

// ===== otadata 选择条目 (对齐 IDF esp_ota_select_entry_t / 二级 bootloader) =====
//
// otadata 分区 (0x2000 = 2 扇区) 含两条 32B 条目, **各占一个扇区**:
//   slot0 @+0x0000, slot1 @+0x1000; 每条: ota_seq u32 @0 | seq_label[20] @4
//   | ota_state u32 @24 | crc u32 @28; 扇区其余 0xFF。
// 二级 bootloader 启动时读两条 (偏移 0 与 0x1000), 取 ota_seq 最大且 crc 通过
// 者为活动镜像, slot = (ota_seq - 1) % app_count (我们 app_count=2 →
// ota_0/ota_1 交替)。无工厂分区且 otadata 全 0xFF 时自愈 (启动 ota_0 并写
// slot0={seq1,valid})。我们 OTA 时把**更高** seq 写入新 seq 映射的槽 (乒乓),
// 旧 valid 条目保留作回滚候选; 新条目写 NEW, 若引导器启用 APP_ROLLBACK
// 会在首次启动时转为 PENDING_VERIFY; 应用连通 WiFi 后由
// confirm_running_image 置 VALID。

/// otadata 未初始化序列号 (擦除态 0xFF)
pub const UNINITIALIZED_SEQUENCE: u32 = 0xFFFF_FFFF;

/// otadata 单扇区大小 (0x1000 = 4096B)
pub const OTADATA_SECTOR_SIZE: u32 = 0x1000;
/// otadata 分区大小 (2 扇区 = 0x2000)
pub const OTADATA_PARTITION_SIZE: u32 = 0x2000;
/// otadata 单条目大小 (32B, 对齐 `esp_ota_select_entry_t`)
pub const OTADATA_ENTRY_SIZE: usize = 32;

/// OTA 镜像状态 (对齐 esp_ota_img_states_t)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum OtaImageState {
    /// 未定义 (0xFFFFFFFF): 擦除态 / 从未写入
    Undefined = 0xFFFF_FFFF,
    /// 新镜像 (未确认)
    New = 0,
    /// 待验证 (回滚候选; 我们不用)
    PendingVerify = 1,
    /// 有效 (确认)
    Valid = 2,
    /// 无效
    Invalid = 3,
    /// 中止
    Aborted = 4,
}

impl OtaImageState {
    pub const fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::New,
            1 => Self::PendingVerify,
            2 => Self::Valid,
            3 => Self::Invalid,
            4 => Self::Aborted,
            _ => Self::Undefined,
        }
    }

    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// otadata 单条目 (32B, 布局对齐 IDF `esp_ota_select_entry_t`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtaDataEntry {
    /// OTA 序列号 (活动镜像取最大值; UNINITIALIZED = 未写入)
    pub ota_seq: u32,
    /// 序列标签 (我们存版本串, ≤19 字符 + NUL)
    pub seq_label: [u8; 20],
    /// 镜像状态
    pub ota_state: OtaImageState,
    /// `ota_seq` 的 CRC32 (校验用)
    pub crc: u32,
}

impl OtaDataEntry {
    /// 构造条目: 自动算 `crc = ota_select_crc(ota_seq)`; `seq_label` 截断到 19 字符
    pub fn new(ota_seq: u32, seq_label: &str, ota_state: OtaImageState) -> Self {
        let mut label = [0u8; 20];
        let b = seq_label.as_bytes();
        // 按字符边界截断: 切断 UTF-8 会让 label_str() 返回空串,
        // 导致 confirm_running_image 永远匹配不上 PENDING 条目。
        let mut n = b.len().min(19);
        while n > 0 && !seq_label.is_char_boundary(n) {
            n -= 1;
        }
        label[..n].copy_from_slice(&b[..n]);
        Self {
            ota_seq,
            seq_label: label,
            ota_state,
            crc: ota_select_crc(ota_seq),
        }
    }

    /// 有效 = 状态为 Valid 且 crc 与 `ota_seq` 匹配
    pub fn is_valid(&self) -> bool {
        self.ota_state == OtaImageState::Valid && self.crc == ota_select_crc(self.ota_seq)
    }

    /// 可启动条目 = 擦除态排除 + crc 匹配 + 状态不是 Invalid/Aborted。
    ///
    /// 对齐 ESP-IDF v5.5.2 `bootloader_common_loader.c`: NEW/PENDING_VERIFY/
    /// VALID 都视为可启动。用于 [`active_seq`] 判断"当前实际运行的槽",
    /// 避免确认失败 (仍为 PENDING_VERIFY) 时把镜像写进正在运行的槽。
    pub fn is_bootable(&self) -> bool {
        self.ota_seq != u32::MAX
            && self.crc == ota_select_crc(self.ota_seq)
            && !matches!(
                self.ota_state,
                OtaImageState::Invalid | OtaImageState::Aborted
            )
    }

    /// 待确认 = 状态为 PendingVerify 且 crc 匹配 (回滚引导器首次启动后)
    pub fn is_pending(&self) -> bool {
        self.ota_state == OtaImageState::PendingVerify && self.crc == ota_select_crc(self.ota_seq)
    }

    /// 需要应用确认 = New（未启用回滚引导器）或 PendingVerify（已启用）
    /// 且 crc 匹配。ota 写入方统一写 `New`，由引导器按配置转为
    /// `PendingVerify`；应用确认后写 `Valid`。
    pub fn needs_confirm(&self) -> bool {
        matches!(
            self.ota_state,
            OtaImageState::New | OtaImageState::PendingVerify
        ) && self.crc == ota_select_crc(self.ota_seq)
    }

    /// 序列标签 (版本串, 截止 NUL)
    pub fn label_str(&self) -> &str {
        let n = self.seq_label.iter().position(|&b| b == 0).unwrap_or(20);
        core::str::from_utf8(&self.seq_label[..n]).unwrap_or("")
    }

    /// 编码为 32B 小端 (字段布局对齐 IDF struct)
    pub fn to_bytes(&self) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[0..4].copy_from_slice(&self.ota_seq.to_le_bytes());
        b[4..24].copy_from_slice(&self.seq_label);
        b[24..28].copy_from_slice(&self.ota_state.as_u32().to_le_bytes());
        b[28..32].copy_from_slice(&self.crc.to_le_bytes());
        b
    }

    /// 从 32B 解码 (`buf` 不足 32B 返回全零/Undefined 条目)
    pub fn from_bytes(buf: &[u8]) -> Self {
        let mut e = Self {
            ota_seq: 0,
            seq_label: [0u8; 20],
            ota_state: OtaImageState::Undefined,
            crc: 0,
        };
        if buf.len() >= 32 {
            e.ota_seq = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
            e.seq_label.copy_from_slice(&buf[4..24]);
            e.ota_state =
                OtaImageState::from_u32(u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]));
            e.crc = u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]);
        }
        e
    }

    /// `seq_label` 作为字符串 (到第一个 NUL; 非 UTF-8 → 空串)
    pub fn label(&self) -> &str {
        let end = self.seq_label.iter().position(|&b| b == 0).unwrap_or(20);
        core::str::from_utf8(&self.seq_label[..end]).unwrap_or("")
    }
}

/// 从 otadata 分区 (≥8KB: 两条各占一扇区) 解析出两条
///
/// entry0 @ buf[0..32], entry1 @ buf[0x1000..0x1020] (对齐 IDF
/// `bootloader_common_read_otadata`: 偏移 0 与 `SPI_SEC_SIZE`)。
/// `buf` 不足 8KB 时缺失部分按未初始化处理。
pub fn read_otadata(buf: &[u8]) -> [OtaDataEntry; 2] {
    let e0 = OtaDataEntry::from_bytes(buf);
    let off = OTADATA_SECTOR_SIZE as usize;
    let e1 = if buf.len() >= off + OTADATA_ENTRY_SIZE {
        OtaDataEntry::from_bytes(&buf[off..off + OTADATA_ENTRY_SIZE])
    } else {
        OtaDataEntry::from_bytes(&[])
    };
    [e0, e1]
}

/// otadata 条目在分区内的字节偏移 (slot 0 → 0, slot 1 → 0x1000)
pub const fn otadata_entry_offset(slot: usize) -> u32 {
    slot as u32 * OTADATA_SECTOR_SIZE
}

/// otadata 条目的 CRC32: reflected CRC-32 (poly 0xEDB88320, init 0, xorout 0xFFFFFFFF)
/// 对 `ota_seq` 的 4 字节小端。真机/IDF 参考值: seq1→0x4743989A, seq2→0x55F63774,
/// seq3→0xED4A5011, seq=0xFFFFFFFF→0x2144DF1C。
pub fn ota_select_crc(ota_seq: u32) -> u32 {
    crc32_init_xorout(&ota_seq.to_le_bytes(), 0, 0xFFFF_FFFF)
}

/// 表驱动 reflected CRC-32, 给定 `init` / `xorout` (通用, 供 otadata 及他处复用)
pub fn crc32_init_xorout(data: &[u8], init: u32, xorout: u32) -> u32 {
    let mut c = init;
    for &b in data {
        c = (c >> 8) ^ CRC32_TABLE[((c ^ (b as u32)) & 0xFF) as usize];
    }
    c ^ xorout
}

const fn build_crc32_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const CRC32_TABLE: [u32; 256] = build_crc32_table();

/// 活动序列号 = 两条中 `is_bootable()` 且 `ota_seq` 最大者; 无可启动条目 → `None`
///
/// 与二级 bootloader 的判定一致: NEW/PENDING_VERIFY/VALID 都算可启动。
/// 若只认 Valid, 运行条目仍是 PENDING_VERIFY (确认失败) 时会回落到另一槽,
/// `next_write` 可能把镜像写进**正在运行**的槽。
pub fn active_seq(entries: &[OtaDataEntry; 2]) -> Option<u32> {
    let mut best: Option<u32> = None;
    for e in entries.iter() {
        if e.is_bootable() {
            best = Some(best.map_or(e.ota_seq, |b| b.max(e.ota_seq)));
        }
    }
    best
}

/// 由序列号推 app slot: `(seq - 1) % app_count` (`seq` 必须 ≥1)
pub fn slot_for_seq(seq: u32, app_count: usize) -> usize {
    // seq=0 只可能来自被构造/损坏的 otadata; 按 1 处理而不是下溢/调试 panic
    let seq = seq.max(1);
    ((seq - 1) % app_count as u32) as usize
}

/// 活动 app slot (0-based; 我们 0=ota_0, 1=ota_1); 无有效条目 → `None`
pub fn active_slot(entries: &[OtaDataEntry; 2], app_count: usize) -> Option<usize> {
    active_seq(entries).map(|s| slot_for_seq(s, app_count))
}

/// OTA 目标计算: 返回 `(新 seq, 写哪条 otadata 槽)`。
///
/// 对齐 IDF `esp_ota_end`: 新 seq = 活动 seq + 1 (无活动条目时从 1 起);
/// 目标槽 = `slot_for_seq(新 seq, app_count)` (双 app 乒乓: seq 奇→slot0,
/// 偶→slot1)。新条目写 NEW (回滚引导器首启转 PENDING_VERIFY, 应用确认后
/// 转 VALID), 旧 valid 条目保留作回滚候选。
pub fn next_write(entries: &[OtaDataEntry; 2], app_count: usize) -> (u32, usize) {
    let active = active_seq(entries).unwrap_or(0);
    let new_seq = active.saturating_add(1);
    (new_seq, slot_for_seq(new_seq, app_count))
}

/// 引导器一次上电的决策结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootDecision {
    /// 选中的槽号 (0=ota_0, 1=ota_1)。
    ///
    /// 两条都不可启动时走 try-all 兜底, `slot` 给出首个尝试的槽 (无 factory
    /// 时固定从 0=ota_0 开始), 此时 `try_all == true`; 调用方据此区分
    /// "选槽" 与 "依次尝试全部 OTA 槽"。
    pub slot: usize,
    /// 引导器在本次上电中写出的条目: `(otadata 条目索引, 新条目)`。
    ///
    /// 顺序即落盘顺序: 先上电开头的 PENDING_VERIFY→ABORTED (索引 0/1 依次),
    /// 再选中条目的 NEW→PENDING_VERIFY。至多 2 条 (两条都 PENDING 时只写
    /// 两次 ABORTED, 不会再选中 NEW)。
    pub writes: heapless::Vec<(usize, OtaDataEntry), 2>,
    /// 是否走了 try-all 兜底 (两条都 invalid, 或两条都 CRC 不符无法选出)
    pub try_all: bool,
}

/// 纯函数: 给定两条 otadata 与 app 槽数, 计算二级引导器一次上电的决策
///
/// 对齐 ESP-IDF v5.5.2 `bootloader_utility.c:379-469`
/// (`bootloader_utility_get_selected_boot_partition`, 启用
/// `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE`、无 factory 分区):
///
/// 1. 先扫描两条条目, 凡 `ota_state == PENDING_VERIFY(1)` 一律改写为
///    `ABORTED(4)` 并落盘 (不看 seq/CRC);
/// 2. 两条都 invalid (`seq == 0xFFFFFFFF` 或状态为 INVALID/ABORTED) 时
///    无 factory → try-all, 从 slot 0 (ota_0) 开始;
/// 3. 否则选「可启动 (非 invalid 且 CRC 正确) 且 seq 最大」者, 平局取条目
///    索引小的 (`MAX(seq0, seq1) == seq0` → 取 0);
/// 4. 选中条目为 `NEW(0)` → 改写为 `PENDING_VERIFY(1)` 并落盘;
/// 5. 槽号 = `(seq - 1) % app_count`, 按 u32 无符号回绕 (seq=0 → slot 1);
/// 6. 若既非两条 invalid、又没有任何可启动条目 (两条均 CRC 不符) → 同样
///    try-all 从 slot 0 开始;
/// 7. 首次自愈写 VALID 不在这里: 它发生在镜像载入成功之后, 见
///    [`apply_image_loaded`]。
///
/// **与 [`active_seq`] 的区别**: `active_seq` 描述的是「应用运行时刻哪个
/// 条目代表当前镜像」, 它把 PENDING_VERIFY 当作可启动条目、不做上电开头的
/// PENDING→ABORTED 改写、也不区分平局取哪条; 而 `boot_decide` 描述的是
/// 上电瞬间引导器的完整落盘决策 (含 PENDING→ABORTED、NEW→PENDING_VERIFY、
/// try-all 兜底以及 seq=0 的回绕槽号)。二者不可互相替代: 例如两条均为
/// PENDING_VERIFY 时 `active_seq` 会返回较大的 seq, 但引导器会先把两条都
/// ABORTED 并走 try-all。
///
/// 本函数不修改入参; 落盘结果通过 [`BootDecision::writes`] 返回, 由调用方
/// 决定如何写 flash。
pub fn boot_decide(entries: &[OtaDataEntry; 2], app_count: usize) -> BootDecision {
    let mut cur = *entries;
    let mut writes: heapless::Vec<(usize, OtaDataEntry), 2> = heapless::Vec::new();

    // 1. 上电开头: 所有 PENDING_VERIFY 一律标 ABORTED 并落盘。
    for (i, e) in cur.iter_mut().enumerate() {
        if e.ota_state == OtaImageState::PendingVerify {
            e.ota_state = OtaImageState::Aborted;
            let _ = writes.push((i, *e));
        }
    }

    // 2. 两条都 invalid (或没有 app 槽) → try-all 从 ota_0 开始。
    let both_invalid = select_invalid(&cur[0]) && select_invalid(&cur[1]);
    if both_invalid || app_count == 0 {
        return BootDecision {
            slot: 0,
            writes,
            try_all: true,
        };
    }

    // 3. 挑选可启动且 seq 最大者; 平局取条目 0。
    // `is_bootable()` 与 IDF `bootloader_common_ota_select_valid` 同义:
    // 非 invalid 且 CRC 正确 (NEW/PENDING/VALID/Undefined 状态都可启动)。
    let valid = [cur[0].is_bootable(), cur[1].is_bootable()];
    let active = match valid {
        [true, true] => {
            if cur[0].ota_seq >= cur[1].ota_seq {
                Some(0)
            } else {
                Some(1)
            }
        },
        [true, false] => Some(0),
        [false, true] => Some(1),
        [false, false] => None,
    };

    // 6. 非 invalid 但两条都 CRC 不符 → 无有效条目, IDF 同样 try-all。
    let Some(active) = active else {
        return BootDecision {
            slot: 0,
            writes,
            try_all: true,
        };
    };

    // 5. 槽号按 IDF 的无符号回绕计算: seq=0 → 0xFFFFFFFF % app_count。
    // 与 [`slot_for_seq`] 的夹取语义不同 (后者把 0 当 1, 得 slot 0)。
    let slot = (cur[active].ota_seq.wrapping_sub(1) % app_count as u32) as usize;

    // 4. 选中的 NEW 条目转 PENDING_VERIFY 并落盘。
    if cur[active].ota_state == OtaImageState::New {
        cur[active].ota_state = OtaImageState::PendingVerify;
        let _ = writes.push((active, cur[active]));
    }

    BootDecision {
        slot,
        writes,
        try_all: false,
    }
}

/// IDF `bootloader_common_ota_select_invalid`: seq 为擦除态或状态为
/// INVALID/ABORTED (不检查 CRC)。
fn select_invalid(e: &OtaDataEntry) -> bool {
    e.ota_seq == UNINITIALIZED_SEQUENCE
        || matches!(e.ota_state, OtaImageState::Invalid | OtaImageState::Aborted)
}

/// 引导器上电流程中的显式事件 (与 [`boot_decide`] 选槽函数解耦)
///
/// 载入成功后的首次自愈写入属于事件副作用, 不放进选槽函数: 选槽只关心
/// otadata 前置状态, 自愈要等镜像真正载入成功 (`load_boot_image` 成功路径)
/// 才知道实际启动的是哪个槽。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootEvent {
    /// 镜像从 `slot` 载入成功 (对应 IDF `set_actual_ota_seq` 调用点)
    ImageLoaded { slot: usize },
}

impl BootEvent {
    /// 把事件应用到已经落盘的 otadata 两条状态上
    pub fn apply(self, entries: &mut [OtaDataEntry; 2]) {
        match self {
            Self::ImageLoaded { slot } => apply_image_loaded(entries, slot),
        }
    }
}

/// 镜像载入成功事件 (`BootEvent::ImageLoaded`) 的首次自愈写入
///
/// 对齐 IDF v5.5.2 `bootloader_utility.c` 的 `ota_has_initial_contents` 与
/// `set_actual_ota_seq`: 仅当 **两条都 invalid** 且 **每条都满足
/// `seq == 0xFFFFFFFF` 或 CRC 不符** 时, 在镜像载入成功后才向 otadata[0]
/// 写入 `{ota_seq = slot + 1, state = VALID, crc = ota_select_crc(seq)}`
/// (IDF 用 `memset(0xFF)` 后只改 seq/state/crc, 故 label 20B 保持 0xFF,
/// 但模型不依赖 label; 槽号仍按 `(seq - 1) % app_count` 映射)。其余情况
/// (含两条 ABORTED 但 seq/CRC 正常) 不写。
///
/// `entries` 必须是**应用了 [`BootDecision::writes`] 之后的落盘状态**:
/// 上电开头的 PENDING→ABORTED 会影响 `select_invalid` 判定 (IDF 先改写
/// 再看 invalid)。`slot` 是实际成功载入的 app 槽号 (try-all 时可能是
/// 回退后命中的 1)。
///
/// 注意: 仅有「两条 seq 全 MAX 或 CRC 不符」还不够——IDF 只在两条都
/// invalid 走 try-all 的分支才置位 `ota_has_initial_contents`。若两条
/// 状态均非 invalid 但 CRC 都不对, 同样 try-all, 却不会自愈。
pub fn apply_image_loaded(entries: &mut [OtaDataEntry; 2], slot: usize) {
    let both_invalid = select_invalid(&entries[0]) && select_invalid(&entries[1]);
    let both_initial_or_bad_crc = entries
        .iter()
        .all(|e| e.ota_seq == UNINITIALIZED_SEQUENCE || e.crc != ota_select_crc(e.ota_seq));
    if both_invalid && both_initial_or_bad_crc {
        // seq = index + 1 (IDF `set_actual_ota_seq`), 固定写 otadata[0];
        // label 按 IDF memset(0xFF) 保留擦除态填充
        let mut entry = OtaDataEntry::new(slot as u32 + 1, "", OtaImageState::Valid);
        entry.seq_label = [0xFFu8; 20];
        entries[0] = entry;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use core::cmp::Ordering;

    const MANIFEST: &str = r#"{
        "firmware": {"version": "2.1.0", "url": "http://192.168.123.14:8003/firmware/xiaozhi.bin"},
        "activation": {"challenge": "abc", "code": "123456", "message": "请输入配网码"}
    }"#;

    #[test]
    fn parses_firmware_version_and_url() {
        let info = parse_manifest(MANIFEST).unwrap();
        assert_eq!(info.version, "2.1.0");
        assert_eq!(info.url, "http://192.168.123.14:8003/firmware/xiaozhi.bin");
    }

    #[test]
    fn parses_optional_sha256_hash() {
        const H: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let body =
            std::format!(r#"{{"firmware":{{"version":"1.0.0","url":"http://x","sha256":"{H}"}}}}"#);
        assert_eq!(parse_manifest(&body).unwrap().sha256, Some(H));
        let body =
            std::format!(r#"{{"firmware":{{"version":"1.0.0","url":"http://x","hash":"{H}"}}}}"#);
        assert_eq!(parse_manifest(&body).unwrap().sha256, Some(H));
        assert_eq!(parse_manifest(MANIFEST).unwrap().sha256, None);
    }

    #[test]
    fn object_window_handles_braces_inside_strings() {
        let body = r#"{"firmware":{"version":"1.0.0","url":"http://x/a}b","note":"{\"k\":\"v\"}"},"mqtt":{"endpoint":"h:1","client_id":"c","username":"u","password":"p}q","publish_topic":"t","subscribe_topic":"s"}}"#;
        let info = parse_manifest(body).unwrap();
        assert_eq!(info.version, "1.0.0");
        assert_eq!(info.url, "http://x/a}b");
        let m = parse_mqtt_config(body).unwrap();
        assert_eq!(m.password, "p}q");
    }

    #[test]
    fn manifest_firmware_missing_fields_keeps_other_sections() {
        const ST: &str = r#""server_time":{"timestamp":1700000000123,"timezone_offset":480}"#;
        const WS: &str = r#""websocket":{"url":"ws://h/","token":"t","version":2}"#;

        // 缺 url: 只丢 firmware 段, server_time/websocket 保留
        let no_url = std::format!(r#"{{"firmware":{{"version":"1.0.0"}},{ST},{WS}}}"#);
        let m = parse_manifest(&no_url).unwrap();
        assert_eq!((m.version, m.url), ("", ""));
        assert_eq!((m.sha256, m.force), (None, false));
        assert_eq!(m.server_time.unwrap().timestamp_ms, 1_700_000_000_123);
        assert_eq!(m.websocket.unwrap().url, "ws://h/");

        // 缺 version
        let no_ver = std::format!(r#"{{"firmware":{{"url":"http://x"}},{ST},{WS}}}"#);
        let m = parse_manifest(&no_ver).unwrap();
        assert_eq!((m.version, m.url), ("", ""));
        assert_eq!(m.server_time.unwrap().timestamp_ms, 1_700_000_000_123);
        assert_eq!(m.websocket.unwrap().url, "ws://h/");

        // version 与 url 都缺
        let neither = std::format!(r#"{{"firmware":{{"sha256":"abcd"}},{ST},{WS}}}"#);
        let m = parse_manifest(&neither).unwrap();
        assert_eq!((m.version, m.url), ("", ""));
        assert_eq!((m.sha256, m.force), (None, false));
        assert_eq!(m.server_time.unwrap().timestamp_ms, 1_700_000_000_123);
        assert_eq!(m.websocket.unwrap().url, "ws://h/");

        // version + url 齐全: firmware 段完整解析
        let full =
            std::format!(r#"{{"firmware":{{"version":"1.0.0","url":"http://x"}},{ST},{WS}}}"#);
        let m = parse_manifest(&full).unwrap();
        assert_eq!((m.version, m.url), ("1.0.0", "http://x"));
        assert_eq!(m.server_time.unwrap().timestamp_ms, 1_700_000_000_123);
        assert_eq!(m.websocket.unwrap().url, "ws://h/");
    }

    #[test]
    fn manifest_firmware_incomplete_without_sections_is_empty() {
        // 只有不完整 firmware: 仍返回空版本清单 (无更新), 而非整体 None
        let m = parse_manifest(r#"{"firmware":{"version":"1.0"}}"#).unwrap();
        assert_eq!((m.version, m.url), ("", ""));
        assert_eq!(m.server_time, None);
        assert_eq!(m.websocket, None);
        assert_eq!(parse_manifest("not json"), None);
    }

    #[test]
    fn parses_force_flag() {
        let one = r#"{"firmware":{"version":"1.0.0","url":"http://x","force":1}}"#;
        assert!(parse_manifest(one).unwrap().force);

        let zero = r#"{"firmware":{"version":"1.0.0","url":"http://x","force":0}}"#;
        assert!(!parse_manifest(zero).unwrap().force);

        // 缺失 → false (现有 MANIFEST 亦覆盖)
        assert!(!parse_manifest(MANIFEST).unwrap().force);

        // 对齐 C++ cJSON_IsNumber: 字符串 "1"/其它数值都不算强制
        let quoted = r#"{"firmware":{"version":"1.0.0","url":"http://x","force":"1"}}"#;
        assert!(!parse_manifest(quoted).unwrap().force);
        let other = r#"{"firmware":{"version":"1.0.0","url":"http://x","force":2}}"#;
        assert!(!parse_manifest(other).unwrap().force);

        // 1.0 是整数值; 1.5 / 1e2 不是 1 (不能静默截断)
        let whole = r#"{"firmware":{"version":"1.0.0","url":"http://x","force":1.0}}"#;
        assert!(parse_manifest(whole).unwrap().force);
        let fraction = r#"{"firmware":{"version":"1.0.0","url":"http://x","force":1.5}}"#;
        assert!(!parse_manifest(fraction).unwrap().force);
        let exp = r#"{"firmware":{"version":"1.0.0","url":"http://x","force":1e2}}"#;
        assert!(!parse_manifest(exp).unwrap().force);
        let plus = r#"{"firmware":{"version":"1.0.0","url":"http://x","force":+1}}"#;
        assert!(!parse_manifest(plus).unwrap().force);
    }

    #[test]
    fn parses_server_time_timezone() {
        // 毫秒时间戳 (超出 u32) + 东八区
        let east = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timestamp":1700000000123,"timezone_offset":480}}"#;
        let st = parse_manifest(east).unwrap().server_time.unwrap();
        assert_eq!(st.timestamp_ms, 1_700_000_000_123);
        assert_eq!(st.timezone_offset_min, 480);
        // 对齐 C++: 本地时间 = timestamp + offset*60000
        assert_eq!(st.epoch_ms(), 1_700_028_800_123);

        // 负时区
        let west = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timestamp":1700000000123,"timezone_offset":-300}}"#;
        let st = parse_manifest(west).unwrap().server_time.unwrap();
        assert_eq!(st.timezone_offset_min, -300);
        assert_eq!(st.epoch_ms(), 1_699_982_000_123);

        // timezone_offset 缺失 → 0 (对齐 C++, 不应用偏移)
        let no_tz =
            r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timestamp":42}}"#;
        let st = parse_manifest(no_tz).unwrap().server_time.unwrap();
        assert_eq!((st.timestamp_ms, st.timezone_offset_min), (42, 0));
        assert_eq!(st.epoch_ms(), 42);
    }

    #[test]
    fn server_time_missing_or_invalid_is_none() {
        // 整个 server_time 缺失
        assert_eq!(parse_manifest(MANIFEST).unwrap().server_time, None);
        // 有对象但缺 timestamp → None, 清单其余字段仍可用
        let no_ts = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timezone_offset":480}}"#;
        let m = parse_manifest(no_ts).unwrap();
        assert_eq!(m.server_time, None);
        assert_eq!(m.version, "1.0.0");
        // timestamp 非数字 / 负数 → None
        let bad = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timestamp":"1700000000123","timezone_offset":480}}"#;
        assert_eq!(parse_manifest(bad).unwrap().server_time, None);
        let neg =
            r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timestamp":-1}}"#;
        assert_eq!(parse_manifest(neg).unwrap().server_time, None);
        // 指数形式 (1.7e12) 必须视为非法, 不能截断成 1
        let exp = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timestamp":1.7e12}}"#;
        assert_eq!(parse_manifest(exp).unwrap().server_time, None);
        // 非零小数同样不接受
        let frac =
            r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timestamp":1.5}}"#;
        assert_eq!(parse_manifest(frac).unwrap().server_time, None);
        // + 前缀非法
        let plus =
            r#"{"firmware":{"version":"1.0.0","url":"http://x"},"server_time":{"timestamp":+42}}"#;
        assert_eq!(parse_manifest(plus).unwrap().server_time, None);
    }

    #[test]
    fn parses_websocket_config() {
        let full = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"websocket":{"url":"ws://192.168.1.7:8000/xiaozhi/v1/","token":"secret","version":2}}"#;
        let ws = parse_manifest(full).unwrap().websocket.unwrap();
        assert_eq!(ws.url, "ws://192.168.1.7:8000/xiaozhi/v1/");
        assert_eq!(ws.token, "secret");
        assert_eq!(ws.version, 2);

        // version 缺失 → 默认 1
        let no_ver = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"websocket":{"url":"ws://h/","token":"t"}}"#;
        assert_eq!(
            parse_manifest(no_ver).unwrap().websocket.unwrap().version,
            1
        );

        // 对齐 C++ `if (version != 0)`: 0 / 越界 / 非整数 → 回退 1
        for v in ["0", "256", "-1", "1.5", "1e2"] {
            let body = std::format!(
                r#"{{"firmware":{{"version":"1.0.0","url":"http://x"}},"websocket":{{"url":"ws://h/","version":{v}}}}}"#
            );
            assert_eq!(
                parse_manifest(&body).unwrap().websocket.unwrap().version,
                1,
                "version={v} 应回退 1"
            );
        }
    }

    #[test]
    fn websocket_missing_sections_do_not_fail_manifest() {
        // 无 websocket 对象
        assert_eq!(parse_manifest(MANIFEST).unwrap().websocket, None);
        // 缺 token → token 为空串, url 仍有效 (C++ 只是不加 Authorization)
        let no_token =
            r#"{"firmware":{"version":"1.0.0","url":"http://x"},"websocket":{"url":"ws://h/"}}"#;
        let m = parse_manifest(no_token).unwrap();
        let ws = m.websocket.unwrap();
        assert_eq!((ws.url, ws.token, ws.version), ("ws://h/", "", 1));
        assert_eq!(m.url, "http://x");
        // 缺 url → 视为无可用 websocket 配置
        let no_url =
            r#"{"firmware":{"version":"1.0.0","url":"http://x"},"websocket":{"token":"t"}}"#;
        assert_eq!(parse_manifest(no_url).unwrap().websocket, None);
        // websocket 不是对象 → None
        let not_obj = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"websocket":"off"}"#;
        assert_eq!(parse_manifest(not_obj).unwrap().websocket, None);
    }

    #[test]
    fn manifest_key_scanning_skips_string_contents() {
        // 字符串值里伪造的 "firmware"/"version" 不能被当成真实字段
        let fake_top = r#"{"note":"evil,\"firmware\":{\"version\":\"9.9.9\",\"url\":\"evil\"}","firmware":{"version":"1.0.0","url":"http://good"}}"#;
        let m = parse_manifest(fake_top).unwrap();
        assert_eq!((m.version, m.url), ("1.0.0", "http://good"));

        // firmware 对象内字符串值里的 "version" 同理
        let fake_inner = r#"{"firmware":{"note":"x, \"version\":\"9.9.9\"","version":"1.0.0","url":"http://good"}}"#;
        assert_eq!(parse_manifest(fake_inner).unwrap().version, "1.0.0");
    }

    #[test]
    fn manifest_without_firmware_parses_optional_sections() {
        // 对齐 C++: 三块独立解析, 仅下发校时/WS 参数也应成功
        let body = r#"{"server_time":{"timestamp":1700000000123,"timezone_offset":480},"websocket":{"url":"ws://h/","token":"t"}}"#;
        let m = parse_manifest(body).unwrap();
        assert_eq!((m.version, m.url), ("", ""));
        assert_eq!((m.sha256, m.force), (None, false));
        assert_eq!(m.server_time.unwrap().timestamp_ms, 1_700_000_000_123);
        assert_eq!(m.websocket.unwrap().url, "ws://h/");

        // 仅 websocket 也可
        let only_ws = r#"{"websocket":{"url":"ws://h/"}}"#;
        assert!(parse_manifest(only_ws).unwrap().websocket.is_some());

        // 没有任何已知 section → None (保持严格)
        assert_eq!(parse_manifest(r#"{"activation":{"code":"123"}}"#), None);
        assert_eq!(parse_manifest("{}"), None);
        assert_eq!(parse_manifest("not json"), None);
    }

    #[test]
    fn manifest_nested_duplicate_and_escaped_values() {
        // 嵌套对象中的同名 key 不算顶层
        let nested = r#"{"wrapper":{"firmware":{"version":"9.9.9","url":"evil"},"server_time":{"timestamp":7}},"firmware":{"version":"1.0.0","url":"http://good"}}"#;
        let m = parse_manifest(nested).unwrap();
        assert_eq!((m.version, m.url), ("1.0.0", "http://good"));
        assert_eq!(m.server_time, None);

        // 重复 key 取首个成员 (对齐 cJSON_GetObjectItem)
        let dup = r#"{"firmware":{"version":"1.0.0","url":"http://first","version":"2.0.0","url":"http://second"}}"#;
        let m = parse_manifest(dup).unwrap();
        assert_eq!((m.version, m.url), ("1.0.0", "http://first"));

        // 转义斜杠不截断值; 零拷贝契约下保留原始转义形式 (`\/` 不解码)
        let escaped = r#"{"firmware":{"version":"1.0.0","url":"http://x"},"websocket":{"url":"ws:\/\/h","token":"t"}}"#;
        assert_eq!(
            parse_manifest(escaped).unwrap().websocket.unwrap().url,
            r"ws:\/\/h"
        );
    }

    #[test]
    fn mqtt_config_ignores_nested_same_name_keys() {
        let body = r#"{"wrapper":{"mqtt":{"endpoint":"evil:1","client_id":"e","username":"e","publish_topic":"e","subscribe_topic":"e"}},"mqtt":{"endpoint":"good:1883","client_id":"c","username":"u","publish_topic":"p","subscribe_topic":"s"}}"#;
        let m = parse_mqtt_config(body).unwrap();
        assert_eq!(m.endpoint, "good:1883");
        assert_eq!(m.client_id, "c");
    }

    #[test]
    fn activation_code_parsed() {
        assert_eq!(parse_activation_code(MANIFEST), Some("123456"));
    }

    #[test]
    fn mqtt_config_parsed_when_gateway_configured() {
        let body = r#"{
            "firmware": {"version": "1.0.0", "url": ""},
            "mqtt": {
                "endpoint": "192.168.123.14:1883",
                "client_id": "GID_gezipai@@@44_1B_F6_D9_58_B0@@@44_1B_F6_D9_58_B0",
                "username": "dXNlcg==",
                "password": "c2ln",
                "publish_topic": "device-server",
                "subscribe_topic": "devices/p2p/44_1B_F6_D9_58_B0"
            }
        }"#;
        let m = parse_mqtt_config(body).unwrap();
        assert_eq!(m.endpoint, "192.168.123.14:1883");
        assert_eq!(m.publish_topic, "device-server");
        assert_eq!(m.subscribe_topic, "devices/p2p/44_1B_F6_D9_58_B0");
        assert_eq!(m.password, "c2ln");
    }

    #[test]
    fn mqtt_config_absent_returns_none() {
        assert_eq!(parse_mqtt_config(MANIFEST), None);
        assert_eq!(parse_mqtt_config("not json"), None);
        // mqtt 对象缺少必要字段
        assert_eq!(parse_mqtt_config(r#"{"mqtt":{"endpoint":"h:1883"}}"#), None);
    }

    #[test]
    fn version_compare_semantics() {
        assert_eq!(compare_versions("1.2.3", "1.2.3"), Ordering::Equal);
        assert_eq!(compare_versions("1.2.4", "1.2.3"), Ordering::Greater);
        assert_eq!(compare_versions("1.2", "1.2.1"), Ordering::Less);
        assert_eq!(compare_versions("2.0.0", "1.9.9"), Ordering::Greater);
        // 多位数逐段比较 (字符串比较会错: "10" < "9")
        assert_eq!(compare_versions("1.10.0", "1.9.0"), Ordering::Greater);
        assert_eq!(compare_versions("0.1.0", "0.1.0-beta"), Ordering::Equal);
    }

    #[test]
    fn same_version_means_no_update() {
        let info = parse_manifest(MANIFEST).unwrap();
        let current = "2.1.0";
        assert_ne!(compare_versions(info.version, current), Ordering::Less);
        let older_current = "1.0.0";
        assert_eq!(
            compare_versions(info.version, older_current),
            Ordering::Greater
        );
    }

    /// 构造一个最小 e9 镜像头 (24B ImageHeader + 8B SegmentHeader + AppDescriptor)
    fn make_image(version: &str, name: &str) -> [u8; 112] {
        let mut img = [0u8; 112];
        img[0] = E9_MAGIC;
        img[1] = 5; // segment_count
        img[2] = 2; // flash_mode
        // AppDescriptor @32
        img[32..36].copy_from_slice(&APP_DESC_MAGIC.to_le_bytes());
        let v = version.as_bytes();
        img[DESC_VERSION_OFF..DESC_VERSION_OFF + v.len()].copy_from_slice(v);
        let n = name.as_bytes();
        img[DESC_NAME_OFF..DESC_NAME_OFF + n.len()].copy_from_slice(n);
        img
    }

    #[test]
    fn validates_e9_header_and_extracts_version() {
        let img = make_image("1.2.3", "xiaozhi-s3");
        let info = validate_image_header(&img).unwrap();
        assert_eq!(info.version, "1.2.3");
        assert_eq!(info.project_name, "xiaozhi-s3");
    }

    #[test]
    fn rejects_bad_magic() {
        let mut img = make_image("1.2.3", "xiaozhi-s3");
        img[0] = 0x00;
        assert_eq!(validate_image_header(&img), None);
        img[0] = E9_MAGIC;
        img[32] = 0xff; // 破坏 app_desc magic
        assert_eq!(validate_image_header(&img), None);
    }

    #[test]
    fn rejects_short_image() {
        assert_eq!(validate_image_header(&[E9_MAGIC; 16]), None);
        assert_eq!(validate_image_header(&[]), None);
    }

    // ===== OTA 失败计数记录 (NVS 0xC000) =====

    #[test]
    fn failure_record_roundtrip_and_layout() {
        let buf = encode_failure_record("2.3.4", 2);
        assert_eq!(buf.len(), 40);
        // 布局: magic@0..4, 版本@4..36 (后续填 0), count@36, 尾部 37..40 为 0xFF
        assert_eq!(&buf[0..4], &FAILURE_RECORD_MAGIC.to_le_bytes());
        assert_eq!(&buf[4..9], b"2.3.4");
        assert!(buf[9..36].iter().all(|&b| b == 0));
        assert_eq!(buf[36], 2);
        assert!(buf[37..40].iter().all(|&b| b == 0xFF));

        let (ver, count) = decode_failure_record(&buf).unwrap();
        assert_eq!(ver.as_str(), "2.3.4");
        assert_eq!(count, 2);
    }

    #[test]
    fn failure_record_rejects_bad_magic() {
        let mut buf = encode_failure_record("1.0.0", 1);
        buf[0] ^= 0xFF;
        assert_eq!(decode_failure_record(&buf), None);
    }

    #[test]
    fn failure_record_count_zero_or_erased_is_none() {
        // count == 0 视为无记录
        assert_eq!(
            decode_failure_record(&encode_failure_record("1.0.0", 0)),
            None
        );
        // count == 0xFF (擦除态) 视为无记录
        assert_eq!(
            decode_failure_record(&encode_failure_record("1.0.0", 0xFF)),
            None
        );
        // 全擦除扇区 (magic 也是 0xFF) → None
        assert_eq!(decode_failure_record(&[0xFFu8; 40]), None);
    }

    #[test]
    fn failure_record_version_length_boundaries() {
        // 19/20/21 字符均在 32B 槽内, 完整保留不截断
        for len in [19usize, 20, 21] {
            let ver: std::string::String = (0..len).map(|_| 'v').collect();
            let buf = encode_failure_record(&ver, 3);
            assert_eq!(&buf[4..4 + len], ver.as_bytes());
            assert!(buf[4 + len..36].iter().all(|&b| b == 0));
            let (got, count) = decode_failure_record(&buf).unwrap();
            assert_eq!(got.as_str(), ver.as_str());
            assert_eq!(count, 3);
        }
        // 恰好 31 字符仍完整; 32 字符截断到 31
        let v31 = "a".repeat(31);
        assert_eq!(
            decode_failure_record(&encode_failure_record(&v31, 1))
                .unwrap()
                .0
                .as_str(),
            v31.as_str()
        );
        let v32 = "a".repeat(32);
        let (got, _) = decode_failure_record(&encode_failure_record(&v32, 1)).unwrap();
        assert_eq!(got.len(), 31);
        assert_eq!(got.as_str(), "a".repeat(31).as_str());
    }

    #[test]
    fn failure_record_truncates_multibyte_utf8_safely() {
        // 中文 3 字节/字: 10 字 = 30B 完整; 11 字 = 33B 截断到 30B (10 字)
        let ten = "固件版本一二三四五六"; // 10 chars * 3B = 30B
        assert_eq!(ten.len(), 30);
        let buf = encode_failure_record(ten, 1);
        let (got, _) = decode_failure_record(&buf).unwrap();
        assert_eq!(got.as_str(), ten);

        let eleven = "固件版本一二三四五六七"; // 11 chars * 3B = 33B
        assert_eq!(eleven.len(), 33);
        let buf = encode_failure_record(eleven, 2);
        // 截断到 30B 字符边界, 不 panic, 且解码仍是合法 UTF-8
        let (got, count) = decode_failure_record(&buf).unwrap();
        assert_eq!(got.as_str(), ten);
        assert_eq!(count, 2);
        assert_eq!(&buf[34..36], &[0, 0]);

        // 混合 ASCII + 中文, 边界落在多字节字符中间时回退到字符起点
        let mixed = "v1.0-版本号"; // 5 + 9 = 14B
        assert_eq!(
            decode_failure_record(&encode_failure_record(mixed, 1))
                .unwrap()
                .0
                .as_str(),
            mixed
        );
    }

    #[test]
    fn failure_record_decode_truncates_at_0xff_legacy_tail() {
        // 旧记录版本槽尾部可能残留擦除态 0xFF: 按 0/0xFF 截断后再做 UTF-8 校验
        let mut buf = [0xFFu8; 40];
        buf[0..4].copy_from_slice(&FAILURE_RECORD_MAGIC.to_le_bytes());
        buf[4..9].copy_from_slice(b"1.2.3");
        buf[36] = 1;
        let (got, count) = decode_failure_record(&buf).unwrap();
        assert_eq!(got.as_str(), "1.2.3");
        assert_eq!(count, 1);

        // 版本槽内非法 UTF-8 (无 0/0xFF 终止符) → None
        let mut bad = [0xFEu8; 40];
        bad[0..4].copy_from_slice(&FAILURE_RECORD_MAGIC.to_le_bytes());
        bad[36] = 1;
        assert_eq!(decode_failure_record(&bad), None);
    }

    // ===== otadata / CRC 参考值回归 =====

    #[test]
    fn ota_crc_matches_idf_reference_values() {
        // 真机/IDF otatool 参考 (reflected CRC-32, init 0, xorout 0xFFFFFFFF)
        assert_eq!(ota_select_crc(1), 0x4743_989A);
        assert_eq!(ota_select_crc(2), 0x55F6_3774);
        assert_eq!(ota_select_crc(3), 0xED4A_5011);
        assert_eq!(ota_select_crc(UNINITIALIZED_SEQUENCE), 0x2144_DF1C);
    }

    #[test]
    fn crc_generic_matches_zlib_for_known_vec() {
        // 标准 zlib CRC-32 (init 0xFFFFFFFF, xorout 0xFFFFFFFF) of "123456789" = 0xCBF43926
        assert_eq!(
            crc32_init_xorout(b"123456789", 0xFFFF_FFFF, 0xFFFF_FFFF),
            0xCBF4_3926
        );
        // 空输入: init ^ xorout
        assert_eq!(crc32_init_xorout(&[], 0, 0xFFFF_FFFF), 0xFFFF_FFFF);
        assert_eq!(crc32_init_xorout(&[], 0xFFFF_FFFF, 0xFFFF_FFFF), 0);
    }

    #[test]
    fn pending_entry_detected() {
        let e = OtaDataEntry::new(3, "1.1.0", OtaImageState::PendingVerify);
        assert!(e.is_pending());
        assert!(!e.is_valid());
        assert_eq!(e.label_str(), "1.1.0");
        let mut bad = e;
        bad.crc ^= 1;
        assert!(!bad.is_pending());
    }

    #[test]
    fn new_and_pending_both_need_confirmation() {
        let new = OtaDataEntry::new(2, "1.0.1", OtaImageState::New);
        assert!(new.needs_confirm());
        assert!(
            !new.is_pending(),
            "New 是写入态, 不是引导器转换后的 PendingVerify"
        );
        assert!(!new.is_valid());

        let pending = OtaDataEntry::new(2, "1.0.1", OtaImageState::PendingVerify);
        assert!(pending.needs_confirm());

        let valid = OtaDataEntry::new(2, "1.0.1", OtaImageState::Valid);
        assert!(!valid.needs_confirm());

        let mut bad = new;
        bad.crc ^= 1;
        assert!(!bad.needs_confirm());
    }

    #[test]
    fn entry_encode_decode_roundtrip() {
        let e = OtaDataEntry::new(7, "1.2.3", OtaImageState::Valid);
        let b = e.to_bytes();
        assert_eq!(b.len(), 32);
        // 字段偏移: seq@0, label@4, state@24, crc@28
        assert_eq!(&b[0..4], &7u32.to_le_bytes());
        assert_eq!(&b[24..28], &2u32.to_le_bytes()); // Valid
        assert_eq!(&b[28..32], &e.crc.to_le_bytes());
        let d = OtaDataEntry::from_bytes(&b);
        assert_eq!(d, e);
        assert_eq!(d.label(), "1.2.3");
        assert!(d.is_valid());
    }

    #[test]
    fn entry_truncates_long_label_and_invalid_crc_detected() {
        let e = OtaDataEntry::new(1, "a-very-long-version-string-42", OtaImageState::Valid);
        assert_eq!(e.label().len(), 19); // 截断
        // 破坏 crc → is_valid 失败
        let mut bad = e;
        bad.crc ^= 0xDEAD;
        assert!(!bad.is_valid());
        // 状态非 Valid → is_valid 失败
        let pend = OtaDataEntry::new(1, "x", OtaImageState::PendingVerify);
        assert!(!pend.is_valid());
    }

    fn erased_otadata() -> [u8; 0x2000] {
        [0xFFu8; 0x2000]
    }

    #[test]
    fn read_otadata_erased_gives_uninitialized() {
        let [a, b] = read_otadata(&erased_otadata());
        assert_eq!(a.ota_seq, UNINITIALIZED_SEQUENCE);
        assert_eq!(a.ota_state, OtaImageState::Undefined);
        assert_eq!(b.ota_seq, UNINITIALIZED_SEQUENCE);
        assert!(!a.is_valid());
        assert_eq!(active_seq(&[a, b]), None);
    }

    #[test]
    fn read_otadata_short_buffer_tolerated() {
        // 不足 8KB: 只有 entry0 可读
        let mut buf = [0xFFu8; 64];
        let e0 = OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid);
        buf[..32].copy_from_slice(&e0.to_bytes());
        let [a, b] = read_otadata(&buf);
        assert_eq!(a.ota_seq, 1);
        assert_eq!(b.ota_seq, 0); // 不足 8KB → 未初始化 (from_bytes(&[]))
        assert!(!b.is_valid());
    }

    #[test]
    fn active_seq_picks_max_valid() {
        // slot0 未初始化, slot1 @+0x1000 = seq5 valid
        let mut buf = erased_otadata();
        let e1 = OtaDataEntry::new(5, "2.0.0", OtaImageState::Valid);
        buf[0x1000..0x1020].copy_from_slice(&e1.to_bytes());
        let [a, b] = read_otadata(&buf);
        assert_eq!(active_seq(&[a, b]), Some(5));
        assert_eq!(active_slot(&[a, b], 2), Some(0)); // (5-1)%2=0 → ota_0
    }

    #[test]
    fn active_seq_counts_pending_verify_as_running() {
        // 运行中的新镜像 seq2 仍是 PENDING_VERIFY (确认失败), 另一槽 seq1 VALID。
        // 引导器把 PENDING_VERIFY 视为可启动: active 必须是 seq2, 否则
        // next_write 会把镜像写进正在运行的 slot1。
        let mut buf = erased_otadata();
        let e0 = OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid);
        let e1 = OtaDataEntry::new(2, "2.0.0", OtaImageState::PendingVerify);
        buf[0..32].copy_from_slice(&e0.to_bytes());
        buf[0x1000..0x1020].copy_from_slice(&e1.to_bytes());
        let [a, b] = read_otadata(&buf);
        assert_eq!(active_seq(&[a, b]), Some(2));
        assert_eq!(active_slot(&[a, b], 2), Some(1));
        assert_eq!(next_write(&[a, b], 2), (3, 0)); // 目标 ota_0, 非运行中的 ota_1

        // ABORTED 条目不可启动: active 回落到 VALID 的 seq3
        let mut buf2 = erased_otadata();
        let e0 = OtaDataEntry::new(4, "3.0.0", OtaImageState::Aborted);
        let e1 = OtaDataEntry::new(3, "2.0.0", OtaImageState::Valid);
        buf2[0..32].copy_from_slice(&e0.to_bytes());
        buf2[0x1000..0x1020].copy_from_slice(&e1.to_bytes());
        let [a, b] = read_otadata(&buf2);
        assert_eq!(active_seq(&[a, b]), Some(3));
    }

    #[test]
    fn unescape_json_handles_escaped_slash_and_unicode() {
        let mut out = heapless::String::<64>::new();
        assert!(unescape_json("ws:\\/\\/192.168.1.7:8000\\/xiaozhi", &mut out).is_some());
        assert_eq!(out.as_str(), "ws://192.168.1.7:8000/xiaozhi");

        assert!(unescape_json("token\\u0031\\u0032\\\"x\\\\y", &mut out).is_some());
        assert_eq!(out.as_str(), "token12\"x\\y");

        // 非法转义 / 孤立代理 / 容量不足 → None
        assert!(unescape_json("a\\q", &mut out).is_none());
        assert!(unescape_json("\\uD83D", &mut out).is_none());
        let mut tiny = heapless::String::<2>::new();
        assert!(unescape_json("abcd", &mut tiny).is_none());
    }

    #[test]
    fn otadata_entry_offset_layout() {
        assert_eq!(otadata_entry_offset(0), 0);
        assert_eq!(otadata_entry_offset(1), 0x1000);
        assert_eq!(OTADATA_PARTITION_SIZE, 0x2000);
        assert_eq!(OTADATA_SECTOR_SIZE, 0x1000);
    }

    #[test]
    fn slot_for_seq_pingpong_two_slots() {
        assert_eq!(slot_for_seq(1, 2), 0); // ota_0
        assert_eq!(slot_for_seq(2, 2), 1); // ota_1
        assert_eq!(slot_for_seq(3, 2), 0); // ota_0
        assert_eq!(slot_for_seq(4, 2), 1); // ota_1
        assert_eq!(slot_for_seq(0, 2), 0); // 损坏的 seq=0 不下溢
    }

    #[test]
    fn next_write_pingpongs_and_bumps_seq() {
        // 起点: 仅 slot0 = seq1 valid (首次自愈后态), 活动=ota_0
        let mut buf = erased_otadata();
        buf[0..32].copy_from_slice(&OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid).to_bytes());
        let [a, b] = read_otadata(&buf);

        // OTA #1: 活动 seq1 → 新 seq2, 目标 slot=(2-1)%2=1
        let (seq, slot) = next_write(&[a, b], 2);
        assert_eq!((seq, slot), (2, 1));

        // 模拟写入: slot1 @+0x1000 = seq2 valid
        let mut buf2 = buf;
        buf2[0x1000..0x1020]
            .copy_from_slice(&OtaDataEntry::new(2, "1.1.0", OtaImageState::Valid).to_bytes());
        let [c, d] = read_otadata(&buf2);
        assert_eq!(active_seq(&[c, d]), Some(2));
        assert_eq!(active_slot(&[c, d], 2), Some(1)); // 现在活动 ota_1

        // OTA #2: 活动 seq2 (slot1) → 新 seq3, 目标 slot=(3-1)%2=0
        let (seq2, slot2) = next_write(&[c, d], 2);
        assert_eq!((seq2, slot2), (3, 0));
        // 写后两条: slot0=seq3, slot1=seq2 → 活动 seq3 → (3-1)%2=0 → ota_0
        let mut buf3 = buf2;
        buf3[0..32]
            .copy_from_slice(&OtaDataEntry::new(3, "1.2.0", OtaImageState::Valid).to_bytes());
        let [e3, f3] = read_otadata(&buf3);
        assert_eq!(active_seq(&[e3, f3]), Some(3));
        assert_eq!(active_slot(&[e3, f3], 2), Some(0));
    }

    // ===== 二级引导器选槽模型 (T1–T21 可离线建模部分) =====

    /// 真实擦除态条目 (otadata 分区全 0xFF 读出的结果: seq=MAX, crc=MAX)
    fn erased_entry() -> OtaDataEntry {
        OtaDataEntry::from_bytes(&[0xFFu8; 32])
    }

    /// 把引导器本次上电写出的条目落到内存中的两条状态上
    fn apply_writes(entries: &[OtaDataEntry; 2], d: &BootDecision) -> [OtaDataEntry; 2] {
        let mut out = *entries;
        for &(idx, entry) in &d.writes {
            out[idx] = entry;
        }
        out
    }

    /// T1: 全擦除 → try-all slot0; 载入成功后自愈写 entry0=(seq1, VALID)
    #[test]
    fn t01_erased_otadata_try_all_and_self_heal() {
        let entries = [erased_entry(), erased_entry()];
        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 0);
        assert!(d.try_all);
        assert!(d.writes.is_empty());

        // 镜像载入成功事件: 两条都 seq=MAX 且都 invalid → 写 entry0=(1, VALID)
        let mut after = apply_writes(&entries, &d);
        BootEvent::ImageLoaded { slot: d.slot }.apply(&mut after);
        assert_eq!(after[0].ota_seq, 1);
        assert_eq!(after[0].ota_state, OtaImageState::Valid);
        assert!(after[0].is_valid());
        assert_eq!(after[0].crc, ota_select_crc(1));
        // IDF memset(0xFF) 后只改 seq/state/crc → label 保持 0xFF 填充
        assert_eq!(after[0].seq_label, [0xFFu8; 20]);
        assert_eq!(after[1], erased_entry());
    }

    /// T2: 两条 ABORTED → try-all slot0, 不自愈
    #[test]
    fn t02_both_aborted_try_all_no_self_heal() {
        let entries = [
            OtaDataEntry::new(2, "2.0.0", OtaImageState::Aborted),
            OtaDataEntry::new(1, "1.0.0", OtaImageState::Aborted),
        ];
        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 0);
        assert!(d.try_all);
        assert!(d.writes.is_empty());

        // 虽两条都 invalid, 但 seq/CRC 均正常 → 不触发首次自愈
        let mut after = apply_writes(&entries, &d);
        apply_image_loaded(&mut after, d.slot);
        assert_eq!(after, entries);
    }

    /// T3: VALID + 擦除 → slot0 无写
    #[test]
    fn t03_valid_plus_erased_keeps_slot0_silent() {
        let entries = [
            OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid),
            erased_entry(),
        ];
        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 0);
        assert!(!d.try_all);
        assert!(d.writes.is_empty());

        let mut after = apply_writes(&entries, &d);
        apply_image_loaded(&mut after, d.slot);
        assert_eq!(after, entries);
    }

    /// T4: VALID + NEW → slot1, 写 PENDING
    #[test]
    fn t04_valid_plus_new_selects_slot1_and_marks_pending() {
        let entries = [
            OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::New),
        ];
        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 1);
        assert!(!d.try_all);
        assert_eq!(d.writes.len(), 1);
        assert_eq!(d.writes[0].0, 1);
        assert_eq!(d.writes[0].1.ota_seq, 2);
        assert_eq!(d.writes[0].1.ota_state, OtaImageState::PendingVerify);
        assert_eq!(d.writes[0].1.crc, ota_select_crc(2));

        // 写盘后 NEW 已变 PENDING; 载入成功不触发自愈
        let mut after = apply_writes(&entries, &d);
        apply_image_loaded(&mut after, d.slot);
        assert_eq!(after[0], entries[0]);
        assert_eq!(after[1].ota_state, OtaImageState::PendingVerify);
    }

    /// T5: VALID + PENDING → 写 ABORTED, 选 slot0 (核心回滚用例)
    #[test]
    fn t05_pending_is_aborted_and_rolls_back_to_slot0() {
        let entries = [
            OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::PendingVerify),
        ];
        // 对比: active_seq 描述运行时刻, 把 PENDING 当可启动 → 认为运行 slot1;
        // 引导器上电却会先 ABORTED 它并回槽 0。二者不可互相替代。
        assert_eq!(active_seq(&entries), Some(2));
        assert_eq!(active_slot(&entries, 2), Some(1));

        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 0);
        assert!(!d.try_all);
        assert_eq!(d.writes.len(), 1);
        assert_eq!(d.writes[0].0, 1);
        assert_eq!(d.writes[0].1.ota_seq, 2);
        assert_eq!(d.writes[0].1.ota_state, OtaImageState::Aborted);

        let after = apply_writes(&entries, &d);
        assert_eq!(after[0], entries[0]);
        assert_eq!(after[1].ota_state, OtaImageState::Aborted);
        assert!(!after[1].is_bootable());
    }

    /// T6: 确认后 VALID → 再 boot 选 slot1
    #[test]
    fn t06_confirmed_image_is_selected_on_next_boot() {
        // T5 上电落盘后的状态: entry0=seq1 VALID, entry1=seq2 ABORTED
        let entries = [
            OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::PendingVerify),
        ];
        let d = boot_decide(&entries, 2);
        let mut state = apply_writes(&entries, &d);
        assert_eq!(state[1].ota_state, OtaImageState::Aborted);

        // 模拟应用 confirm_running_image: 用 OtaDataEntry::new(seq, label, Valid)
        // 把待确认条目写回 VALID (这里假设本次确认的是 seq2 的新镜像)
        state[1] = OtaDataEntry::new(2, "2.0.0", OtaImageState::Valid);
        // 对齐应用侧确认写回: 擦除后写 VALID, crc 正常, 两端可互相验证

        let d2 = boot_decide(&state, 2);
        assert_eq!(d2.slot, 1);
        assert!(!d2.try_all);
        assert!(d2.writes.is_empty());
    }

    /// T7: 运行版本不匹配不确认 → boot 时 abort 并回槽 0
    #[test]
    fn t07_version_mismatch_never_confirms_and_rolls_back() {
        // 回滚后的旧应用 (1.0.0) 看到待确认条目 label=2.0.0 不匹配, 不确认;
        // 下一次上电引导器把 PENDING 标 ABORTED 并回到槽 0。
        let entries = [
            OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::PendingVerify),
        ];
        assert_ne!(entries[1].label_str(), "1.0.0");
        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 0);
        assert_eq!(d.writes.len(), 1);
        assert_eq!(
            d.writes[0],
            (1, OtaDataEntry::new(2, "2.0.0", OtaImageState::Aborted))
        );
        let after = apply_writes(&entries, &d);
        assert_eq!(after[1].ota_state, OtaImageState::Aborted);
        assert!(after[0].is_valid());
    }

    /// T8: VALID + NEW 但 CRC 错 → 选 slot0, 不触发 NEW→PENDING
    #[test]
    fn t08_bad_crc_new_entry_ignored_no_pending_write() {
        let mut bad_new = OtaDataEntry::new(2, "2.0.0", OtaImageState::New);
        bad_new.crc ^= 1;
        assert!(!bad_new.is_bootable());
        let entries = [OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid), bad_new];

        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 0);
        assert!(!d.try_all);
        // 坏 CRC 的 NEW 未被选中 → 绝不改写成 PENDING_VERIFY
        assert!(d.writes.is_empty());

        let mut after = apply_writes(&entries, &d);
        apply_image_loaded(&mut after, d.slot);
        assert_eq!(after, entries);
    }

    /// T10: 两条 VALID (seq2 / seq1) → slot1 (条目索引≠槽号)
    #[test]
    fn t10_entry_index_is_not_slot_number() {
        // 选中的是 entry0 (seq2 最大), 但 (2-1)%2=1 → 槽 1=ota_1
        let entries = [
            OtaDataEntry::new(2, "2.0.0", OtaImageState::Valid),
            OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid),
        ];
        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 1);
        assert!(!d.try_all);
        assert!(d.writes.is_empty());
        assert_eq!(slot_for_seq(2, 2), d.slot);
    }

    /// T11: 平局 seq 3/3 → 取 entry0 → slot0
    #[test]
    fn t11_tie_breaks_to_entry0() {
        // 两条 VALID 平局 → 取 entry0; 两边 seq 都是 3, 槽号均为 (3-1)%2=0
        let both_valid = [
            OtaDataEntry::new(3, "3.0.0", OtaImageState::Valid),
            OtaDataEntry::new(3, "3.0.0", OtaImageState::Valid),
        ];
        let d = boot_decide(&both_valid, 2);
        assert_eq!(d.slot, 0);
        assert!(d.writes.is_empty());

        // 可观测的平局判定: entry0=VALID, entry1=NEW, 同为 seq3。
        // 正确取 entry0 → 不写; 若误取 entry1 会触发 NEW→PENDING 写。
        let tie_new = [
            OtaDataEntry::new(3, "3.0.0", OtaImageState::Valid),
            OtaDataEntry::new(3, "3.0.0", OtaImageState::New),
        ];
        let d2 = boot_decide(&tie_new, 2);
        assert_eq!(d2.slot, 0);
        assert!(d2.writes.is_empty());
    }

    /// T13: 反例 — 两条 invalid 且坏镜像在 ota_0 → try-all 仍选 slot0
    ///
    /// 这是「try-all 没有记忆」的反例: 即使 ota_0 是已知的坏镜像 (ABORTED),
    /// 引导器也不会回滚到旧槽 ota_1, 而是仍从 ota_0 起试。
    #[test]
    fn t13_try_all_has_no_memory_still_starts_at_bad_ota0() {
        // 坏镜像 seq3 映射槽 0; 旧条目 seq2 Invalid 映射槽 1
        let entries = [
            OtaDataEntry::new(3, "3.0.0", OtaImageState::Aborted),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::Invalid),
        ];
        let d = boot_decide(&entries, 2);
        assert!(d.try_all);
        // 不是回滚到旧槽 (1), 而是固定从 ota_0 (已知坏槽) 重新试起
        assert_eq!(d.slot, 0);
        assert_ne!(d.slot, 1);
        assert!(d.writes.is_empty());
    }

    /// T14: 双 PENDING → 双 ABORTED + try-all
    #[test]
    fn t14_both_pending_both_aborted_then_try_all() {
        let entries = [
            OtaDataEntry::new(1, "1.0.0", OtaImageState::PendingVerify),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::PendingVerify),
        ];
        let d = boot_decide(&entries, 2);
        assert!(d.try_all);
        assert_eq!(d.slot, 0);
        assert_eq!(d.writes.len(), 2);
        assert_eq!(
            d.writes[0],
            (0, OtaDataEntry::new(1, "1.0.0", OtaImageState::Aborted))
        );
        assert_eq!(
            d.writes[1],
            (1, OtaDataEntry::new(2, "2.0.0", OtaImageState::Aborted))
        );

        let after = apply_writes(&entries, &d);
        assert_eq!(after[0].ota_state, OtaImageState::Aborted);
        assert_eq!(after[1].ota_state, OtaImageState::Aborted);
    }

    /// T15: seq=0 回绕 → slot1 (并记录与 `slot_for_seq` 的差异)
    #[test]
    fn t15_seq_zero_wraps_to_slot1_unlike_slot_for_seq() {
        // 损坏的 seq=0 但 CRC 自洽 → 引导器视为可启动条目
        let entries = [
            OtaDataEntry::new(0, "corrupt", OtaImageState::Valid),
            erased_entry(),
        ];
        assert!(entries[0].is_bootable());

        let d = boot_decide(&entries, 2);
        assert!(!d.try_all);
        assert!(d.writes.is_empty());
        // IDF: (uint32_t)(0 - 1) % 2 = 0xFFFFFFFF % 2 = 1 → slot1
        assert_eq!(d.slot, 1);
        // 现有 slot_for_seq 把 seq=0 夹到 1 → slot0, 语义不同 (见其文档)
        assert_eq!(slot_for_seq(0, 2), 0);
        assert_ne!(d.slot, slot_for_seq(0, 2));
    }

    /// T20: 无已确认槽时 `next_write` 会写正在运行的槽
    ///
    /// 风险: try-all 从 ota_0 启动 (运行槽 0), 但 `active_seq` 返回 None →
    /// `next_write` 算出 (seq=1, 槽 0), 目标正是正在运行的 ota_0:
    /// OTA 擦写失败或新镜像不启动时没有任何旧槽条目可回退。
    #[test]
    fn t20_next_write_targets_running_slot_without_confirmed_entry() {
        // 场景 A: 两条擦除 → try-all 从槽 0 运行
        let er = [erased_entry(), erased_entry()];
        let d = boot_decide(&er, 2);
        assert_eq!(d.slot, 0);
        assert!(d.try_all);
        assert!(!er.iter().any(|e| e.is_valid()));
        assert_eq!(active_seq(&er), None);
        let (seq, target) = next_write(&er, 2);
        assert_eq!((seq, target), (1, 0));
        assert_eq!(target, d.slot); // 写进正在运行的槽

        // 场景 B: 两条 ABORTED → 同样 try-all 槽 0, next_write 仍指向槽 0
        let ab = [
            OtaDataEntry::new(3, "3.0.0", OtaImageState::Aborted),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::Aborted),
        ];
        let d2 = boot_decide(&ab, 2);
        assert_eq!(d2.slot, 0);
        assert_eq!(next_write(&ab, 2), (1, 0));
        assert_eq!(next_write(&ab, 2).1, d2.slot);
    }

    // ----- 补充: 未编号的组合边界 (离线可建模) -----

    /// 一条 PENDING + 一条 NEW: 落盘顺序为先 ABORTED 旧条, 再 PENDING 新条
    #[test]
    fn pending_and_new_write_order_and_slot() {
        let entries = [
            OtaDataEntry::new(1, "1.0.0", OtaImageState::PendingVerify),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::New),
        ];
        let d = boot_decide(&entries, 2);
        assert_eq!(d.slot, 1);
        assert!(!d.try_all);
        assert_eq!(d.writes.len(), 2);
        assert_eq!(
            d.writes[0],
            (0, OtaDataEntry::new(1, "1.0.0", OtaImageState::Aborted))
        );
        assert_eq!(
            d.writes[1],
            (
                1,
                OtaDataEntry::new(2, "2.0.0", OtaImageState::PendingVerify)
            )
        );
    }

    /// 两条都非 invalid 但 CRC 均不符 → try-all 且不自愈
    ///
    /// IDF 在 else 分支 `get_active_otadata == -1` 时 boot_index=FACTORY_INDEX
    /// (-1), `load_boot_image` 从 -1 以后仍按 0,1 顺序尝试, 但
    /// `ota_has_initial_contents` 未置位 → 不写 VALID。
    #[test]
    fn both_bad_crc_non_invalid_try_all_without_self_heal() {
        let mut a = OtaDataEntry::new(1, "1.0.0", OtaImageState::Valid);
        a.crc ^= 1;
        let mut b = OtaDataEntry::new(2, "2.0.0", OtaImageState::New);
        b.crc ^= 1;
        let entries = [a, b];
        let d = boot_decide(&entries, 2);
        assert!(d.try_all);
        assert_eq!(d.slot, 0);
        assert!(d.writes.is_empty());

        let mut after = apply_writes(&entries, &d);
        apply_image_loaded(&mut after, d.slot);
        assert_eq!(after, entries);
    }

    /// 一条擦除 + 一条 CRC 正常但 ABORTED → 虽两条 invalid, 不触发自愈
    #[test]
    fn self_heal_requires_both_seq_max_or_bad_crc() {
        let entries = [
            erased_entry(),
            OtaDataEntry::new(2, "2.0.0", OtaImageState::Aborted),
        ];
        let d = boot_decide(&entries, 2);
        assert!(d.try_all);
        assert_eq!(d.slot, 0);
        let mut after = apply_writes(&entries, &d);
        apply_image_loaded(&mut after, d.slot);
        assert_eq!(after, entries);
    }

    /// 自愈条目编号用实际载入槽: try-all 回退命中槽 1 时写 entry0=(seq2, VALID)
    ///
    /// 对齐 IDF `set_actual_ota_seq`: `ota_seq = index + 1`, 固定写 otadata[0];
    /// 槽号仍按 `(seq-1)%2` 映射回 slot1。
    #[test]
    fn self_heal_uses_actually_loaded_slot() {
        let entries = [erased_entry(), erased_entry()];
        let d = boot_decide(&entries, 2);
        assert!(d.try_all);
        let mut after = apply_writes(&entries, &d);
        apply_image_loaded(&mut after, 1);
        assert_eq!(after[0].ota_seq, 2);
        assert_eq!(after[0].ota_state, OtaImageState::Valid);
        assert!(after[0].is_valid());
        assert_eq!(after[0].seq_label, [0xFFu8; 20]);
        assert_eq!(slot_for_seq(after[0].ota_seq, 2), 1);
        assert_eq!(after[1], erased_entry());
        // 再 boot 一次: entry0 seq2 VALID → slot1, 无写
        let d2 = boot_decide(&after, 2);
        assert_eq!(d2.slot, 1);
        assert!(d2.writes.is_empty());
    }
}

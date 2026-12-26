//! 米家智能插座3（cuco.plug.v3）实时功率：miio/MIoT 局域网 UDP 54321
//! 直连，不经云端。电脑插在这个插座上，读数即整机功耗，UPTIME 卡
//! 第四列 PLUG。只读一个属性（siid 11 / piid 2 electric-power，单位 W），
//! 绝不写入——插座断电等于电脑断电。
//!
//! token 与热水器遥控 app 共用同一份文件
//! （`%APPDATA%\heater-remote\mijia.json` 或 `$MIJIA_TOKENS`，
//! token-extractor 原始格式），按 MAC 匹配。文件缺失/无匹配时本模块
//! 整体降级：PLUG 显示 `--`，面板其余功能不受影响。
//!
//! 帧格式与真机坑（hello 全 0xff、校验和在 header 与密文之间）来自
//! vanward-remote 的 `docs/mijia.md`，那边三台设备真机验证过。

use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::net::UdpSocket;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PORT: u16 = 54321;
const MAGIC: u16 = 0x2131;
const HEADER: usize = 16;
const TRAILER: usize = 16;
/// 插座 MAC（token 文件按它匹配，扫描定位也按它验明正身）。
const PLUG_MAC: [u8; 6] = [0xCC, 0x4D, 0x75, 0x5D, 0xEC, 0x4D];
/// 上次已知地址；只是提示，问不到就扫网段重新定位。
const PLUG_HINT: &str = "192.168.2.4";
/// 单次收包超时。hello + 命令两趟，最坏约 800ms，不拖 1 秒节奏太久。
const TIMEOUT: Duration = Duration::from_millis(400);
/// 扫网段时听回包的时长。
const SCAN_LISTEN: Duration = Duration::from_millis(600);

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

fn md5(parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Md5::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn key_iv(token: &[u8; 16]) -> ([u8; 16], [u8; 16]) {
    let key = md5(&[token]);
    let iv = md5(&[&key, token]);
    (key, iv)
}

/// 32 字节 hello：magic + 长度，其余全 0xff。填 0 的 hello 被设备
/// 静默丢弃（真机坑，见 vanward-remote docs/mijia.md）。
fn hello_bytes() -> [u8; 32] {
    let mut out = [0xffu8; 32];
    out[0..2].copy_from_slice(&MAGIC.to_be_bytes());
    out[2..4].copy_from_slice(&32u16.to_be_bytes());
    out
}

/// 加密并组帧一条 JSON 请求。布局：header | MD5 校验和 | AES 密文。
fn encode(body: &Value, device_id: u32, ts: u32, token: &[u8; 16]) -> Vec<u8> {
    let mut plain = serde_json::to_vec(body).expect("serde_json::Value serialises");
    plain.push(0);
    let (key, iv) = key_iv(token);
    let pad = 16 - plain.len() % 16;
    plain.resize(plain.len() + pad, pad as u8);
    let len = plain.len();
    let mut cipher = plain;
    Aes128CbcEnc::new(&key.into(), &iv.into())
        .encrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut cipher, len)
        .expect("already padded");

    let frame_len = (HEADER + cipher.len() + TRAILER) as u16;
    let mut header = Vec::with_capacity(HEADER);
    header.extend_from_slice(&MAGIC.to_be_bytes());
    header.extend_from_slice(&frame_len.to_be_bytes());
    header.extend_from_slice(&0u32.to_be_bytes());
    header.extend_from_slice(&device_id.to_be_bytes());
    header.extend_from_slice(&ts.to_be_bytes());

    let checksum = md5(&[&header, token, &cipher]);
    let mut out = header;
    out.extend_from_slice(&checksum);
    out.extend_from_slice(&cipher);
    out
}

/// 解一帧：返回 (device_id, ts, JSON 正文)。hello 回包正文为 None。
fn decode(buf: &[u8], token: &[u8; 16]) -> Result<(u32, u32, Option<Value>), String> {
    if buf.len() < HEADER + TRAILER {
        return Err(format!("帧太短 {}B", buf.len()));
    }
    if u16::from_be_bytes([buf[0], buf[1]]) != MAGIC {
        return Err("magic 不对".to_string());
    }
    let device_id = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let ts = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let (header, rest) = buf.split_at(HEADER);
    if rest.len() == TRAILER {
        return Ok((device_id, ts, None));
    }
    let (checksum, cipher) = rest.split_at(TRAILER);
    if md5(&[header, token, cipher]) != checksum {
        return Err("校验和不匹配（token 错？）".to_string());
    }
    let (key, iv) = key_iv(token);
    let mut plain = cipher.to_vec();
    Aes128CbcDec::new(&key.into(), &iv.into())
        .decrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut plain)
        .map_err(|_| "解密失败".to_string())?;
    let pad = *plain.last().unwrap_or(&0) as usize;
    if !(1..=16).contains(&pad) || pad > plain.len() {
        return Err("填充不对".to_string());
    }
    plain.truncate(plain.len() - pad);
    while plain.last() == Some(&0) {
        plain.pop();
    }
    let body = serde_json::from_slice(&plain).map_err(|e| format!("JSON: {e}"))?;
    Ok((device_id, ts, Some(body)))
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 12 {
        return None;
    }
    let mut out = [0u8; 6];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_token(s: &str) -> Option<[u8; 16]> {
    let s = s.trim();
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// 递归收集 token-extractor JSON 里所有 {mac, token}。
fn collect_tokens(v: &Value, out: &mut Vec<([u8; 6], [u8; 16])>) {
    match v {
        Value::Object(o) => {
            if let (Some(m), Some(t)) = (
                o.get("mac").and_then(Value::as_str).and_then(parse_mac),
                o.get("token").and_then(Value::as_str).and_then(parse_token),
            ) {
                out.push((m, t));
            }
            for x in o.values() {
                collect_tokens(x, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_tokens(x, out)),
        _ => {}
    }
}

fn token_file() -> PathBuf {
    if let Some(p) = std::env::var_os("MIJIA_TOKENS") {
        return PathBuf::from(p);
    }
    std::env::var_os("APPDATA")
        .map(|d| PathBuf::from(d).join("heater-remote").join("mijia.json"))
        .unwrap_or_else(|| PathBuf::from("mijia.json"))
}

/// 插座只读客户端。`addr` 是已定位的地址，问不到时由调用方决定
/// 何时重新定位（扫描有代价，不每秒扫）。
pub struct PlugClient {
    token: [u8; 16],
    addr: Option<String>,
    last_scan: Option<Instant>,
}

impl PlugClient {
    /// 从共用 token 文件按 MAC 取插座 token。
    pub fn load() -> Result<Self, String> {
        let path = token_file();
        let text = std::fs::read_to_string(&path)
            .map_err(|_| format!("找不到 token 文件 {}", path.display()))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{} 不是合法 JSON: {e}", path.display()))?;
        let mut found = Vec::new();
        collect_tokens(&v, &mut found);
        let token = found
            .iter()
            .find(|(m, _)| *m == PLUG_MAC)
            .map(|(_, t)| *t)
            .ok_or_else(|| format!("{} 里没有插座的 token（按 MAC 匹配）", path.display()))?;
        Ok(Self {
            token,
            addr: None,
            last_scan: None,
        })
    }

    /// 一趟 hello + 命令。回包能用本 token 解开校验和，本身就是
    /// 身份证明，不必再查 MAC。
    fn round_trip(&self, ip: &str, req: &Value) -> Result<Value, String> {
        let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
        sock.set_read_timeout(Some(TIMEOUT))
            .map_err(|e| e.to_string())?;
        sock.connect((ip, PORT)).map_err(|e| e.to_string())?;
        sock.send(&hello_bytes()).map_err(|e| e.to_string())?;
        let mut buf = [0u8; 1024];
        let n = sock
            .recv(&mut buf)
            .map_err(|_| format!("插座无应答（{ip}）"))?;
        let (device_id, ts, _) = decode(&buf[..n], &self.token)?;
        let pkt = encode(req, device_id, ts.wrapping_add(1), &self.token);
        sock.send(&pkt).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 4096];
        let n = sock
            .recv(&mut buf)
            .map_err(|_| format!("插座无应答（{ip}）"))?;
        let (_, _, body) = decode(&buf[..n], &self.token)?;
        match body {
            Some(Value::Object(mut o)) => {
                if let Some(err) = o.remove("error") {
                    return Err(format!("插座拒绝: {err}"));
                }
                Ok(Value::Object(o))
            }
            _ => Err("回应不是 JSON 对象".to_string()),
        }
    }

    fn power_at(&self, ip: &str) -> Result<f32, String> {
        let rep = self.round_trip(
            ip,
            &json!({"id": 1, "method": "get_properties",
                    "params": [{"did": "11-2", "siid": 11, "piid": 2}]}),
        )?;
        parse_power(&rep)
    }

    /// 扫提示地址所在 /24，逐个候选验 MAC，返回插座当前地址。
    fn locate(&mut self) -> Result<String, String> {
        self.last_scan = Some(Instant::now());
        let prefix = PLUG_HINT.rsplit_once('.').map_or("192.168.2", |(a, _)| a);
        let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
        let hello = hello_bytes();
        for i in 1..=254u32 {
            let _ = sock.send_to(&hello, (format!("{prefix}.{i}"), PORT));
        }
        sock.set_read_timeout(Some(Duration::from_millis(50)))
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + SCAN_LISTEN;
        let mut seen = std::collections::BTreeSet::new();
        let mut buf = [0u8; 256];
        while Instant::now() < deadline {
            if let Ok((n, a)) = sock.recv_from(&mut buf) {
                if n >= 32 {
                    seen.insert(a.ip().to_string());
                }
            }
        }
        for ip in seen {
            if let Ok(info) =
                self.round_trip(&ip, &json!({"id": 1, "method": "miIO.info", "params": []}))
            {
                let mac = info
                    .get("result")
                    .and_then(|r| r.get("mac"))
                    .and_then(Value::as_str)
                    .and_then(parse_mac);
                if mac == Some(PLUG_MAC) {
                    return Ok(ip);
                }
            }
        }
        Err("插座不在线".to_string())
    }

    /// 读一次实时功率（W）。已定位地址优先，其次提示地址；
    /// 都问不到且距上次扫描超过 30 秒才扫网段重新定位。
    pub fn read_power(&mut self) -> Result<f32, String> {
        if let Some(ip) = self.addr.clone() {
            match self.power_at(&ip) {
                Ok(w) => return Ok(w),
                Err(_) => self.addr = None,
            }
        }
        if let Ok(w) = self.power_at(PLUG_HINT) {
            self.addr = Some(PLUG_HINT.to_string());
            return Ok(w);
        }
        let scan_due = self
            .last_scan
            .map(|t| t.elapsed() >= Duration::from_secs(30))
            .unwrap_or(true);
        if !scan_due {
            return Err("插座无应答".to_string());
        }
        let ip = self.locate()?;
        let w = self.power_at(&ip)?;
        self.addr = Some(ip);
        Ok(w)
    }
}

/// 从 get_properties 回包里取 11/2 的值；code 非 0 或缺项即错误，
/// 不拿 0 冒充读数。
fn parse_power(rep: &Value) -> Result<f32, String> {
    for v in rep
        .get("result")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if v.get("siid").and_then(Value::as_u64) == Some(11)
            && v.get("piid").and_then(Value::as_u64) == Some(2)
        {
            if v.get("code").and_then(Value::as_i64).unwrap_or(-1) != 0 {
                return Err("插座功率属性不可读".to_string());
            }
            return v
                .get("value")
                .and_then(Value::as_f64)
                .map(|w| w as f32)
                .ok_or_else(|| "插座功率无数值".to_string());
        }
    }
    Err("插座回包缺功率项".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // python-miio 参考实现的测试 token，两边帧必须逐字节一致。
    const TOKEN_HEX: &str = "b4159275447858fdff4a75b087ac6b1a";

    #[test]
    fn token_and_mac_parse() {
        assert!(parse_token(TOKEN_HEX).is_some());
        assert!(parse_token("zz").is_none());
        assert_eq!(parse_mac("CC:4D:75:5D:EC:4D"), Some(PLUG_MAC));
        assert_eq!(parse_mac("cc4d755dec4d"), Some(PLUG_MAC));
        assert_eq!(parse_mac("nope"), None);
    }

    #[test]
    fn frame_round_trips() {
        let token = parse_token(TOKEN_HEX).unwrap();
        let body = json!({"id": 1, "method": "get_properties",
                          "params": [{"did": "11-2", "siid": 11, "piid": 2}]});
        let pkt = encode(&body, 0x1234_5678, 42, &token);
        let (did, ts, decoded) = decode(&pkt, &token).unwrap();
        assert_eq!(did, 0x1234_5678);
        assert_eq!(ts, 42);
        assert_eq!(decoded, Some(body));
        // 错 token 校验和过不了。
        let mut wrong = token;
        wrong[0] ^= 1;
        assert!(decode(&pkt, &wrong).is_err());
    }

    #[test]
    fn hello_is_all_ff_after_length() {
        let h = hello_bytes();
        assert_eq!(&h[0..4], &[0x21, 0x31, 0x00, 0x20]);
        assert!(h[4..].iter().all(|b| *b == 0xff));
    }

    #[test]
    fn power_parse_requires_code_zero() {
        let ok =
            json!({"result": [{"did": "11-2", "siid": 11, "piid": 2, "code": 0, "value": 187.5}]});
        assert_eq!(parse_power(&ok).unwrap(), 187.5);
        let bad = json!({"result": [{"did": "11-2", "siid": 11, "piid": 2, "code": -4004}]});
        assert!(parse_power(&bad).is_err());
        assert!(parse_power(&json!({"result": []})).is_err());
    }

    #[test]
    fn collect_tokens_finds_plug_by_mac() {
        let v = json!([{"name": "plug", "mac": "CC:4D:75:5D:EC:4D", "token": TOKEN_HEX},
                       {"name": "fan", "mac": "34:FA:1C:D0:4E:BA", "token": TOKEN_HEX}]);
        let mut found = Vec::new();
        collect_tokens(&v, &mut found);
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|(m, _)| *m == PLUG_MAC));
    }
}

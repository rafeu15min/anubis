//! As faixas de verdade de um torrent de anime, pelo Anime Tosho: ele baixa
//! os torrents de anime públicos (Nyaa, nekoBT, AniDex…) e publica o
//! MediaInfo de cada arquivo — os idiomas de cada faixa de áudio e de
//! legenda. O nome da versão engana: "MULTi" e "Multi-Audio" podem não ter
//! português (japonês, inglês, hindi, tâmil…), e "Dual Audio" pode trazer
//! legenda em português sem dizer. Achado pelo hash do torrent, então vale
//! para a versão de qualquer indexador.
//!
//! Torrent que o Tosho não tem (ou ainda não processou) fica sem faixas, e
//! vale o nome da versão, como antes.
//!
//! O que se sabe fica em `state_dir/faixas.json` por hash: faixas achadas por
//! semanas, "não tem" por horas; erro e 429 nunca (seriam "não tem" por
//! engano). Consultas em fila na ordem pedida, poucas ao mesmo tempo, cada
//! resposta entregue na hora; o que estourar o prazo segue em segundo plano
//! e vai para o cache. Quem pediu sabe quantas ficaram sem resposta
//! (`Lookup::pending`): "não sei" não é "não tem".

use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc};
use tracing::{info, warn};

const API: &str = "https://feed.animetosho.net/json?show=torrent&btih=";
const FILE: &str = "faixas.json";
/// consultas ao mesmo tempo por pedido (é um serviço gratuito)
const POOL: usize = 3;
/// tentativas de um hash que leva 429
const ATTEMPTS: u32 = 3;
/// teto da espera pedida num 429
const MAX_PAUSE: Duration = Duration::from_secs(120);
/// faixas achadas valem por semanas (o torrent não muda)
const KEEP_FOUND: i64 = 30 * 86400;
/// "não tem" (desconhecido ou ainda não processado): pergunta de novo depois disso
const KEEP_EMPTY: i64 = 6 * 3600;

/// Idiomas das faixas, como o MediaInfo escreve ("Japanese", "Portuguese (BR)").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tracks {
    pub audio: Vec<String>,
    pub subs: Vec<String>,
}

impl Tracks {
    pub fn portuguese_audio(&self) -> bool {
        self.audio.iter().any(|l| l.starts_with("Portuguese"))
    }

    pub fn portuguese_subs(&self) -> bool {
        self.subs.iter().any(|l| l.starts_with("Portuguese"))
    }

    /// tem áudio neste idioma ("Japanese", como o Sonarr escreve o original;
    /// o MediaInfo às vezes escreve "Japanese (JP)")
    pub fn has_audio(&self, language: &str) -> bool {
        self.audio.iter().any(|l| l == language || l.strip_prefix(language).is_some_and(|r| r.starts_with(" (")))
    }

    /// Os idiomas do áudio no formato do Radarr/Sonarr (para o `languages` da versão).
    pub fn arr_languages(&self) -> Vec<Value> {
        let mut out: Vec<Value> = vec![];
        for l in &self.audio {
            let name = if l.starts_with("Portuguese") { "Portuguese (Brazil)" } else { l.as_str() };
            if !name.is_empty() && !out.iter().any(|v| v["name"] == name) {
                out.push(serde_json::json!({ "name": name }));
            }
        }
        out
    }

    /// As faixas de áudio que o ffprobe leu (tag de idioma, título) no nome
    /// do MediaInfo; None se nenhuma diz o idioma (aí é "não sei").
    pub(crate) fn from_probe<'a>(audio: impl Iterator<Item = (&'a str, &'a str)>) -> Option<Tracks> {
        let names: Vec<String> = audio.map(|(lang, title)| language_name(lang, title)).collect();
        names.iter().any(|n| !n.is_empty()).then_some(Tracks { audio: names, subs: vec![] })
    }
}

/// Tag ISO do ffprobe ("por", "jpn") → nome do MediaInfo; o título
/// ("Português (Brasil)", "Dublado") vale para o português sem tag.
fn language_name(lang: &str, title: &str) -> String {
    let t = title.to_lowercase();
    if ["portug", "brasil", "brazil", "dublad"].iter().any(|k| t.contains(k)) {
        return "Portuguese (BR)".into();
    }
    let name = match crate::subs::language(lang).1.as_str() {
        "pt-BR" | "pt" => "Portuguese (BR)",
        "en" => "English",
        "ja" => "Japanese",
        "es" => "Spanish",
        "fr" => "French",
        "it" => "Italian",
        "de" => "German",
        "und" => "",
        other => return other.to_owned(),
    };
    name.to_owned()
}

/// O que se sabe de um hash (gravado em `faixas.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Known {
    /// quando (segundos desde 1970)
    at: i64,
    /// None: o Tosho respondeu e não tem as faixas
    tracks: Option<Tracks>,
}

impl Known {
    fn fresh(&self, now: i64) -> bool {
        now - self.at < if self.tracks.is_some() { KEEP_FOUND } else { KEEP_EMPTY }
    }
}

/// Resposta de uma consulta.
#[derive(Debug, Clone, PartialEq)]
enum Reply {
    Found(Tracks),
    /// respondeu, mas não tem o torrent (404) ou as faixas
    Empty,
    /// 429: a espera pedida (Retry-After), se veio
    Busy(Option<Duration>),
    /// rede, erro do servidor, resposta ilegível: não vale lembrar
    Failed,
}

/// Uma consulta terminada, com quantas vezes perguntou e quantos 429 levou.
struct Asked {
    hash: String,
    reply: Reply,
    requests: usize,
    busy: usize,
}

/// O resultado de um pedido: as faixas achadas e os hashes sem resposta a
/// tempo (prazo, erro, 429).
#[derive(Debug, Default)]
pub struct Lookup {
    pub tracks: HashMap<String, Tracks>,
    pub pending: HashSet<String>,
    /// hashes pedidos (sem repetir)
    pub asked: usize,
}

struct Inner {
    http: Client,
    api: String,
    cache: Mutex<HashMap<String, Known>>,
    /// None: só em memória
    path: Option<PathBuf>,
    /// depois de um 429, ninguém pergunta antes disto
    calm: Mutex<Instant>,
}

pub struct Tosho(Arc<Inner>);

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Tosho {
    /// Com `state_dir`, o que já se sabe vem de `faixas.json` (vencidos fora).
    pub fn new(state_dir: Option<PathBuf>) -> anyhow::Result<Self> {
        Self::with_api(API.into(), state_dir)
    }

    fn with_api(api: String, state_dir: Option<PathBuf>) -> anyhow::Result<Self> {
        let path = state_dir.map(|d| d.join(FILE));
        let t = now();
        let saved: HashMap<String, Known> = path.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let cache = saved.into_iter().filter(|(_, k)| k.fresh(t)).collect();
        let http = Client::builder().timeout(Duration::from_secs(15)).build()?;
        Ok(Self(Arc::new(Inner { http, api, cache: Mutex::new(cache), path, calm: Mutex::new(Instant::now()) })))
    }

    /// As faixas de vários torrents (hash em hexadecimal), na ordem dada, até
    /// `limit`: o que não respondeu a tempo fica em `pending`, mas a consulta
    /// segue em segundo plano e vai para o cache.
    pub async fn tracks(&self, hashes: &[String], limit: Duration) -> Lookup {
        let mut out = Lookup::default();
        let todo = self.split_cached(hashes, &mut out).await;
        let hits = out.asked - todo.len();
        out.pending.extend(todo.iter().cloned());
        if todo.is_empty() {
            return out;
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(self.0.clone().drive(todo, tx, hits));
        let deadline = tokio::time::Instant::now() + limit;
        while let Ok(Some((h, reply))) = tokio::time::timeout_at(deadline, rx.recv()).await {
            out.record(h, reply);
        }
        out
    }

    /// Guarda faixas achadas por outro caminho (o ffprobe do começo do torrent).
    pub async fn remember(&self, hash: &str, tracks: Tracks) {
        self.0.cache.lock().await.insert(hash.to_lowercase(), Known { at: now(), tracks: Some(tracks) });
        self.0.save().await;
    }

    /// Põe em `out` o que o cache já sabe e devolve os hashes que faltam
    /// consultar, na ordem pedida e sem repetir.
    async fn split_cached(&self, hashes: &[String], out: &mut Lookup) -> Vec<String> {
        let cache = self.0.cache.lock().await;
        let t = now();
        let mut seen = HashSet::new();
        let mut todo = vec![];
        for h in hashes.iter().map(|h| h.to_lowercase()).filter(|h| seen.insert(h.clone())) {
            match cache.get(&h).filter(|k| k.fresh(t)) {
                Some(Known { tracks: Some(tr), .. }) => _ = out.tracks.insert(h, tr.clone()),
                Some(_) => {}
                None => todo.push(h),
            }
        }
        out.asked = seen.len();
        todo
    }
}

impl Lookup {
    fn record(&mut self, h: String, reply: Reply) {
        match reply {
            Reply::Found(t) => _ = self.tracks.insert(h.clone(), t),
            Reply::Empty => {}
            Reply::Busy(_) | Reply::Failed => return,
        }
        self.pending.remove(&h);
    }
}

impl Inner {
    /// Consulta `todo` na ordem, `POOL` por vez, entregando cada resposta
    /// assim que chega; no fim grava o cache e conta no log.
    async fn drive(self: Arc<Self>, todo: Vec<String>, tx: mpsc::UnboundedSender<(String, Reply)>, hits: usize) {
        let started = Instant::now();
        let total = todo.len();
        let mut queue = todo.into_iter();
        let mut set = tokio::task::JoinSet::new();
        for h in queue.by_ref().take(POOL) {
            set.spawn(self.clone().ask(h));
        }
        let (mut requests, mut busy, mut found, mut unknown) = (0, 0, 0, 0);
        while let Some(done) = set.join_next().await {
            if let Some(h) = queue.next() {
                set.spawn(self.clone().ask(h));
            }
            let Ok(a) = done else { continue };
            (requests, busy) = (requests + a.requests, busy + a.busy);
            found += usize::from(matches!(a.reply, Reply::Found(_)));
            unknown += usize::from(matches!(a.reply, Reply::Busy(_) | Reply::Failed));
            self.keep(&a.hash, &a.reply).await;
            let _ = tx.send((a.hash, a.reply));
        }
        self.save().await;
        info!("Anime Tosho: {total} hashes, {hits} do cache, {requests} consultas, {found} com faixas, {unknown} sem resposta, {busy} 429 em {:.1?}", started.elapsed());
    }

    /// Pergunta um hash; num 429 espera (Retry-After ou 2, 4, 8 s, para todos)
    /// e tenta de novo, até `ATTEMPTS`.
    async fn ask(self: Arc<Self>, hash: String) -> Asked {
        let mut busy = 0;
        for attempt in 0..ATTEMPTS {
            let calm = *self.calm.lock().await;
            tokio::time::sleep_until(calm.into()).await;
            let reply = fetch(&self.http, &self.api, &hash).await;
            let Reply::Busy(after) = reply else { return Asked { hash, reply, requests: attempt as usize + 1, busy } };
            busy += 1;
            let pause = after.unwrap_or(Duration::from_secs(2 << attempt)).min(MAX_PAUSE);
            let mut calm = self.calm.lock().await;
            *calm = (*calm).max(Instant::now() + pause);
        }
        warn!("Anime Tosho: {hash} levou 429 {ATTEMPTS} vezes; fica sem resposta");
        Asked { hash, reply: Reply::Busy(None), requests: ATTEMPTS as usize, busy }
    }

    /// Só resposta de verdade entra no cache (erro e 429 não).
    async fn keep(&self, hash: &str, reply: &Reply) {
        let tracks = match reply {
            Reply::Found(t) => Some(t.clone()),
            Reply::Empty => None,
            Reply::Busy(_) | Reply::Failed => return,
        };
        self.cache.lock().await.insert(hash.to_owned(), Known { at: now(), tracks });
    }

    /// Grava o cache (sem os vencidos) de uma vez (`disk::save_json`).
    async fn save(&self) {
        let Some(path) = &self.path else { return };
        let mut cache = self.cache.lock().await;
        let t = now();
        cache.retain(|_, k| k.fresh(t));
        crate::disk::save_json_or_warn(path, &*cache).await;
    }
}

async fn fetch(http: &Client, api: &str, hash: &str) -> Reply {
    let res = match http.get(format!("{api}{hash}")).send().await {
        Ok(r) => r,
        Err(e) => {
            warn!("Anime Tosho: {e:#}");
            return Reply::Failed;
        }
    };
    let status = res.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let after = res.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse().ok());
        return Reply::Busy(after.map(Duration::from_secs));
    }
    if status.is_server_error() {
        return Reply::Failed;
    }
    if !status.is_success() {
        return Reply::Empty;
    }
    match res.json::<Value>().await {
        Ok(v) => parse(&v).map_or(Reply::Empty, Reply::Found),
        Err(_) => Reply::Failed,
    }
}

/// As faixas do primeiro arquivo com MediaInfo (o vídeo; num pacote, os
/// episódios têm as mesmas faixas). Legendas extraídas pelo Tosho valem
/// quando o MediaInfo não lista nenhuma.
pub(crate) fn parse(v: &Value) -> Option<Tracks> {
    let files = v["files"].as_array()?;
    let file = files.iter().find(|f| f["info"]["mediainfo"].is_string())?;
    let mut t = Tracks::default();
    for block in file["info"]["mediainfo"].as_str().unwrap_or_default().split("\n\n") {
        let head = block.lines().next().unwrap_or_default();
        let lang = block
            .lines()
            .find_map(|l| l.strip_prefix("Language").and_then(|r| r.trim_start().strip_prefix(':')).map(|v| v.trim().to_owned()))
            .unwrap_or_default();
        if head.starts_with("Audio") {
            t.audio.push(lang);
        } else if head.starts_with("Text") {
            t.subs.push(lang);
        }
    }
    if t.subs.is_empty() {
        t.subs = file["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["type"] == "subtitle")
            .filter_map(|a| a["info"]["language"].as_str().map(str::to_owned))
            .collect();
    }
    (!t.audio.is_empty()).then_some(t)
}

/// O hash de uma versão do Prowlarr: o campo `infoHash` ou o do magnet.
pub(crate) fn info_hash(release: &Value) -> Option<String> {
    if let Some(h) = release["infoHash"].as_str().filter(|h| h.len() == 40) {
        return Some(h.to_lowercase());
    }
    [&release["magnetUrl"], &release["guid"]].into_iter().filter_map(Value::as_str).find_map(|m| {
        let h = m.strip_prefix("magnet:?")?.split('&').find_map(|p| p.strip_prefix("xt=urn:btih:"))?;
        (h.len() == 40 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| h.to_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const MI: &str = "General\nComplete name : a.mkv\n\nVideo\nID : 1\nFormat : AV1\n\nAudio #1\nID : 2\nLanguage                                 : Japanese\n\nAudio #2\nLanguage : Portuguese (BR)\n\nText #1\nTitle : Full Subtitles\nLanguage : English\n\nText #2\nTitle : Brazilian_CR\nLanguage : Portuguese (BR)";

    #[test]
    fn reads_the_languages_of_each_track() {
        let v = json!({ "files": [{ "info": null }, { "info": { "mediainfo": MI }, "attachments": [] }] });
        let t = parse(&v).unwrap();
        assert_eq!(t.audio, ["Japanese", "Portuguese (BR)"]);
        assert_eq!(t.subs, ["English", "Portuguese (BR)"]);
        assert!(t.portuguese_audio() && t.portuguese_subs() && t.has_audio("Japanese"));
        assert_eq!(t.arr_languages(), [json!({ "name": "Japanese" }), json!({ "name": "Portuguese (Brazil)" })]);
    }

    #[test]
    fn multi_audio_without_portuguese_is_not_dubbed() {
        let mi = "Audio #1\nLanguage : Japanese\n\nAudio #2\nLanguage : English\n\nAudio #3\nLanguage : Hindi\n\nText #1\nLanguage : English";
        let t = parse(&json!({ "files": [{ "info": { "mediainfo": mi } }] })).unwrap();
        assert!(!t.portuguese_audio() && !t.portuguese_subs());
    }

    #[test]
    fn extracted_subtitles_count_when_mediainfo_has_none() {
        let v = json!({ "files": [{ "info": { "mediainfo": "Audio\nLanguage : Japanese" }, "attachments": [
            { "type": "subtitle", "info": { "language": "Portuguese (Brazil)" } }, { "type": "font", "info": {} } ] }] });
        assert_eq!(parse(&v).unwrap().subs, ["Portuguese (Brazil)"]);
        // nada processado: sem faixas
        assert_eq!(parse(&json!({ "files": [] })), None);
        assert_eq!(parse(&json!({ "error": "Requested torrent not found" })), None);
    }

    #[test]
    fn original_language_with_region() {
        let t = Tracks { audio: vec!["Japanese (JP)".into()], subs: vec![] };
        assert!(t.has_audio("Japanese") && !t.has_audio("Japan") && !t.has_audio("English"));
    }

    #[test]
    fn hash_from_field_or_magnet() {
        let h = "05bd3a45348e1338117e89cf1e25fd76b7a30de3";
        assert_eq!(info_hash(&json!({ "infoHash": h.to_uppercase() })), Some(h.to_owned()));
        assert_eq!(info_hash(&json!({ "guid": format!("magnet:?xt=urn:btih:{h}&dn=x") })), Some(h.to_owned()));
        assert_eq!(info_hash(&json!({ "guid": "https://nyaa.si/view/1" })), None);
    }

    #[test]
    fn probe_tags_become_mediainfo_names() {
        let t = Tracks::from_probe([("jpn", ""), ("eng", ""), ("por", ""), ("", "Português (Brasil)"), ("hun", "")].into_iter()).unwrap();
        assert_eq!(t.audio, ["Japanese", "English", "Portuguese (BR)", "Portuguese (BR)", "hun"]);
        assert!(t.portuguese_audio() && t.has_audio("Japanese"));
        // nenhuma faixa diz o idioma: "não sei", não "sem português"
        assert_eq!(Tracks::from_probe([("", ""), ("und", "Stereo")].into_iter()), None);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("anubis-tosho-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn jp() -> Tracks {
        Tracks { audio: vec!["Japanese".into()], ..Default::default() }
    }

    #[tokio::test]
    async fn split_cached_keeps_the_order_and_the_ttl() {
        let tosho = Tosho::new(None).unwrap();
        let t = now();
        let entries = [
            ("aaa", t, Some(jp())),
            ("bbb", t - 3600, None),
            ("old", t - 7 * 3600, None),
            ("gone", t - 31 * 86400, Some(jp())),
            ("week", t - 10 * 86400, Some(jp())),
        ];
        {
            let mut cache = tosho.0.cache.lock().await;
            cache.extend(entries.map(|(h, at, tracks)| (h.to_owned(), Known { at, tracks })));
        }
        let mut out = Lookup::default();
        let hashes = ["zzz", "AAA", "old", "bbb", "ccc", "gone", "CCC", "week", "mmm"].map(String::from);
        let todo = tosho.split_cached(&hashes, &mut out).await;
        // fora do cache (ou vencidos), na ordem pedida e sem repetir
        assert_eq!(todo, ["zzz", "old", "ccc", "gone", "mmm"]);
        assert_eq!(out.tracks.keys().collect::<HashSet<_>>(), HashSet::from([&"aaa".to_owned(), &"week".to_owned()]));
        assert_eq!(out.asked, 8);
    }

    /// Servidor HTTP de mentira: "busy…" leva 429, "found…" tem faixas, o
    /// resto 404. Devolve a URL da API e o contador de pedidos.
    async fn fake_tosho() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}/json?btih=", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        tokio::spawn(serve(listener, hits.clone()));
        (api, hits)
    }

    async fn serve(listener: tokio::net::TcpListener, count: Arc<AtomicUsize>) {
        while let Ok((sock, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(answer(sock));
        }
    }

    async fn answer(mut sock: tokio::net::TcpStream) {
        let mut buf = [0u8; 2048];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        let body = json!({ "files": [{ "info": { "mediainfo": MI } }] }).to_string();
        let res = if req.contains("btih=busy") {
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        } else if req.contains("btih=found") {
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        };
        let _ = sock.write_all(res.as_bytes()).await;
    }

    /// Espera a gravação em segundo plano (o `drive` grava no fim).
    async fn saved(dir: &std::path::Path) -> HashMap<String, Known> {
        for _ in 0..50 {
            if let Some(m) = std::fs::read(dir.join(FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
                return m;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("faixas.json não foi gravado")
    }

    #[tokio::test]
    async fn busy_is_pending_and_never_cached_answers_persist() {
        let (api, hits) = fake_tosho().await;
        let dir = scratch("persist");
        let tosho = Tosho::with_api(api.clone(), Some(dir.clone())).unwrap();
        let hashes = ["busy1", "found1", "none1"].map(String::from);
        let got = tosho.tracks(&hashes, Duration::from_secs(10)).await;
        assert_eq!(got.tracks.get("found1"), Some(&parse(&json!({ "files": [{ "info": { "mediainfo": MI } }] })).unwrap()));
        // 429 três vezes: "não sei", nem faixas nem "não tem"
        assert_eq!(got.pending, HashSet::from(["busy1".to_owned()]));
        assert_eq!(got.asked, 3);
        assert_eq!(hits.load(Ordering::SeqCst), 2 + ATTEMPTS as usize);
        let file = saved(&dir).await;
        assert!(file["found1"].tracks.is_some() && file["none1"].tracks.is_none() && !file.contains_key("busy1"));
        // reiniciado: o que se sabe vem do disco, sem rede; o 429 é perguntado de novo
        let again = Tosho::with_api(api, Some(dir)).unwrap();
        let before = hits.load(Ordering::SeqCst);
        let got = again.tracks(&hashes, Duration::from_secs(10)).await;
        assert!(got.tracks.contains_key("found1") && got.pending.contains("busy1"));
        assert_eq!(hits.load(Ordering::SeqCst) - before, ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn deadline_leaves_pending_and_finishes_in_background() {
        let (api, _) = fake_tosho().await;
        let dir = scratch("late");
        let tosho = Tosho::with_api(api, Some(dir.clone())).unwrap();
        let hashes: Vec<String> = (0..8).map(|i| format!("found{i}")).collect();
        let got = tosho.tracks(&hashes, Duration::ZERO).await;
        assert_eq!((got.asked, got.pending.len()), (8, 8 - got.tracks.len()));
        // ninguém esperou, mas tudo chega ao cache e ao disco
        assert_eq!(saved(&dir).await.len(), 8);
        let got = tosho.tracks(&hashes, Duration::ZERO).await;
        assert_eq!((got.tracks.len(), got.pending.len()), (8, 0));
    }
}

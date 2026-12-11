//! Dublagem automática: filmes e episódios da biblioteca sem áudio em
//! português ganham a faixa PT-BR quando uma dublagem aparece nas fontes.
//!
//! - De 6 em 6 h (ou na hora, por POST /autodub/…) lista no Radarr/Sonarr os
//!   arquivos sem português (nem no nome nem nas faixas que o mediainfo leu),
//!   fora os títulos de idioma original português e os especiais. Antes de
//!   buscar, o ffprobe confere o arquivo (uma sonda por título, guardada em
//!   memória por data e tamanho): achou faixa PT, conta como dublado.
//! - Para cada um, a busca de dublagem (`dub_sources`) e o "juntar dublagem"
//!   com o arquivo da biblioteca como vídeo (`start_dub`): só a dublagem é
//!   baixada, a sincronia é conferida contra o arquivo da biblioteca e a faixa
//!   PT-BR entra nele (vídeo, áudio original e legendas ficam).
//! - Tenta também versões que dizem ter zero fontes: sem ninguém esperando dá
//!   para esperar, e os sites brasileiros informam 0 em quase tudo.
//! - Sem dublagem nas fontes, tenta de novo em 2 dias; com faixas de versões
//!   ainda sem resposta (Anime Tosho lento), é "não sei": de novo em 1 h, e a
//!   consulta termina em segundo plano. Uma dublagem que não serviu (parada,
//!   cortes diferentes) fica marcada por 30 dias.
//! - Um título por vez; fora os pedidos na hora, só com o site ocioso (quem
//!   assiste não divide a internet) e com pausa entre as buscas, que os
//!   indexadores castigam rajadas.

use crate::mux::{LibraryVideo, Step, Target, is_portuguese, pick_tracks};
use crate::orchestrator::Orchestrator;
use crate::search::Kind;
use crate::services::Method;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tracing::{info, warn};

const STATE_FILE: &str = "dublagem.json";
const SWEEP: Duration = Duration::from_secs(6 * 3600);
/// site sem ninguém por este tempo antes de começar um título (fora os pedidos)
const QUIET: Duration = Duration::from_secs(10 * 60);
/// entre uma busca e outra
const PAUSE: Duration = Duration::from_secs(30);
/// buscas por passada (o resto fica para a próxima)
const MAX_SEARCHES: usize = 30;
/// dublagens tentadas por título numa passada
const MAX_TRIES: usize = 3;
const RETRY_NOTHING: i64 = 2 * 86400;
/// faixas pendentes: o cache enche em segundo plano, pergunta logo
const RETRY_PENDING: i64 = 3600;
const RETRY_FAILED: i64 = 3 * 86400;
const FORGET_FAILED: i64 = 30 * 86400;

/// Por que a dublagem ainda não entrou — código estável para a página
/// (a `note` traz o detalhe em texto).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    /// faixas do Anime Tosho ainda sem resposta
    PendingTracks,
    /// versões sem resposta do parse do Sonarr/Radarr
    ParseFailed,
    /// a DHT (bitmagnet) não respondeu
    DhtDown,
    /// tudo conferido, nenhuma dublagem
    NoSource,
    /// a dublagem achada não bateu com o vídeo (sincronia, faixas, import)
    SyncFailed,
    /// a dublagem achada ficou parada: ninguém compartilhando
    NoSeeders,
    /// busca com erro, arquivo ausente, pouco espaço
    Other,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Entry {
    /// não tentar antes disto (segundos desde 1970)
    next: i64,
    note: String,
    /// sem ele (estado gravado antes do campo existir), a página usa só a `note`
    #[serde(default)]
    reason: Option<Reason>,
    /// dublagens que não serviram: guid → quando
    #[serde(default)]
    failed: HashMap<String, i64>,
}

#[derive(Default)]
pub struct AutoDub {
    state: Mutex<Option<HashMap<String, Entry>>>,
    /// pedidos na hora (passam na frente e não esperam o site ficar ocioso)
    urgent: Mutex<Vec<String>>,
    wake: Notify,
    /// o que o ffprobe achou nos arquivos que o Radarr/Sonarr dizem sem português
    probed: ProbeCache,
}

/// (data de modificação, tamanho): mudou, a sonda vale de novo.
type Stamp = (std::time::SystemTime, u64);

fn stamp(file: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(file).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Sondas do ffprobe por arquivo, só em memória: arquivo trocado (data ou
/// tamanho) não vale; falha da sonda não entra (é "não sei").
#[derive(Default)]
struct ProbeCache(std::sync::Mutex<HashMap<PathBuf, (Stamp, bool)>>);

impl ProbeCache {
    fn get(&self, file: &Path) -> Option<bool> {
        let now = stamp(file)?;
        let map = self.0.lock().ok()?;
        map.get(file).filter(|(s, _)| *s == now).map(|(_, pt)| *pt)
    }
    fn put(&self, file: &Path, at: Stamp, portuguese: bool) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(file.to_owned(), (at, portuguese));
        }
    }
}

/// Um arquivo da biblioteca sem português.
struct Item {
    target: Target,
    /// id no Radarr (filme) ou no Sonarr (episódio): o da busca
    arr_id: i64,
    title: String,
    /// caminho como o Radarr/Sonarr o veem, e o id do arquivo
    path: String,
    file_id: i64,
}

impl Item {
    fn key(&self) -> String {
        let (kind, id) = self.target.key();
        key(kind, id)
    }
    fn kind(&self) -> Kind {
        self.target.key().0
    }
}

pub(crate) fn key(kind: Kind, id: i64) -> String {
    format!("{}:{id}", if kind == Kind::Movie { "movie" } else { "episode" })
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Português no arquivo: no que o Radarr/Sonarr entenderam do nome ou nas
/// faixas que o mediainfo leu ("por/eng" na API; ["por", "eng"] no webhook).
pub(crate) fn has_portuguese(file: &Value) -> bool {
    let audio = &file["mediaInfo"]["audioLanguages"];
    let tracks: Vec<String> = match audio.as_array() {
        Some(list) => list.iter().filter_map(|l| l.as_str().map(str::to_lowercase)).collect(),
        None => audio.as_str().unwrap_or_default().to_lowercase().split(['/', ',', ' ']).map(str::to_owned).collect(),
    };
    file["languages"].as_array().into_iter().flatten().any(|l| l["name"].as_str().is_some_and(|n| n.starts_with("Portuguese")))
        || tracks.iter().any(|l| ["por", "pob", "pt", "ptb", "portuguese"].contains(&l.as_str()))
}

fn portuguese_original(item: &Value) -> bool {
    crate::stream::original_language(item).is_some_and(|l| l.starts_with("Portuguese"))
}

impl Orchestrator {
    /// Português no arquivo da biblioteca: o que o Radarr/Sonarr dizem ou,
    /// quando não, o que o ffprobe já achou na passada da dublagem (só o
    /// cache: aqui não sonda).
    pub(crate) fn library_portuguese(&self, file: &Value) -> bool {
        has_portuguese(file) || file["path"].as_str().is_some_and(|p| self.autodub.probed.get(&self.cfg.host_path(p)) == Some(true))
    }

    /// Confirma com o ffprobe um arquivo que o Radarr/Sonarr dizem sem
    /// português. `None` = não sei (sonda falhou ou arquivo ausente).
    async fn probe_portuguese(&self, item: &Item) -> Option<bool> {
        let host = self.cfg.host_path(&item.path);
        if let Some(pt) = self.autodub.probed.get(&host) {
            return Some(pt);
        }
        let at = stamp(&host)?;
        match self.probe_file(&host).await {
            Ok(p) => {
                let pt = p.tracks.iter().any(is_portuguese);
                self.autodub.probed.put(&host, at, pt);
                Some(pt)
            }
            Err(e) => {
                warn!("{}: ffprobe não respondeu ({e:#}); segue como sem português", item.title);
                None
            }
        }
    }

    /// Filmes e episódios da biblioteca sem português.
    async fn without_portuguese(&self) -> Result<Vec<Item>> {
        let mut out = vec![];
        if let Some(radarr) = &self.radarr {
            for m in radarr.get_json("movie").await?.as_array().into_iter().flatten() {
                let f = &m["movieFile"];
                if m["hasFile"].as_bool() != Some(true) || self.library_portuguese(f) || portuguese_original(m) {
                    continue;
                }
                out.push(Item {
                    target: Target::Movie { tmdb: m["tmdbId"].as_i64().unwrap_or(0), movie_id: m["id"].as_i64().unwrap_or(0) },
                    arr_id: m["id"].as_i64().unwrap_or(0),
                    title: m["title"].as_str().unwrap_or_default().to_owned(),
                    path: f["path"].as_str().unwrap_or_default().to_owned(),
                    file_id: f["id"].as_i64().unwrap_or(0),
                });
            }
        }
        if let Some(sonarr) = &self.sonarr {
            for s in sonarr.get_json("series").await?.as_array().into_iter().flatten() {
                let series_id = s["id"].as_i64().unwrap_or(0);
                if s["statistics"]["episodeFileCount"].as_i64() == Some(0) || portuguese_original(s) {
                    continue;
                }
                let files: HashMap<i64, Value> = sonarr
                    .get_json(&format!("episodefile?seriesId={series_id}"))
                    .await?
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|f| !self.library_portuguese(f))
                    .map(|f| (f["id"].as_i64().unwrap_or(0), f.clone()))
                    .collect();
                if files.is_empty() {
                    continue;
                }
                let episodes = sonarr.episodes_raw(series_id).await?;
                // um arquivo com dois episódios (episódio duplo) fica de fora
                let mut count: HashMap<i64, usize> = HashMap::new();
                for e in &episodes {
                    *count.entry(e["episodeFileId"].as_i64().unwrap_or(0)).or_default() += 1;
                }
                let mut eps: Vec<&Value> = episodes
                    .iter()
                    .filter(|e| e["seasonNumber"].as_i64().unwrap_or(0) > 0)
                    .filter(|e| e["episodeFileId"].as_i64().is_some_and(|f| files.contains_key(&f) && count[&f] == 1))
                    .collect();
                eps.sort_by_key(|e| (e["seasonNumber"].as_i64(), e["episodeNumber"].as_i64()));
                for e in eps {
                    let (season, episode) = (e["seasonNumber"].as_i64().unwrap_or(0), e["episodeNumber"].as_i64().unwrap_or(0));
                    let f = &files[&e["episodeFileId"].as_i64().unwrap_or(0)];
                    out.push(Item {
                        target: Target::Episode { episode_id: e["id"].as_i64().unwrap_or(0), series_id, season, episode },
                        arr_id: e["id"].as_i64().unwrap_or(0),
                        title: format!("{} — S{season:02}E{episode:02}", s["title"].as_str().unwrap_or_default()),
                        path: f["path"].as_str().unwrap_or_default().to_owned(),
                        file_id: f["id"].as_i64().unwrap_or(0),
                    });
                }
            }
        }
        Ok(out)
    }

    /// Pede a dublagem na hora: filme (id do TMDB), episódio (id do Sonarr) ou
    /// série (id do TVDB: os episódios dela sem português). Devolve as chaves.
    pub async fn autodub_now(&self, kind: Kind, id: i64) -> Result<Vec<String>> {
        let keys = match kind {
            Kind::Movie | Kind::Episode => vec![key(kind, id)],
            Kind::Series => {
                let sonarr = self.sonarr.as_ref().context("Sonarr não configurado")?;
                let series = sonarr.find("series", "tvdbId", id).await?.context("série fora do Sonarr")?;
                let series_id = series["id"].as_i64().unwrap_or(0);
                self.without_portuguese()
                    .await?
                    .into_iter()
                    .filter(|i| matches!(i.target, Target::Episode { series_id: s, .. } if s == series_id))
                    .map(|i| i.key())
                    .collect()
            }
        };
        self.autodub.urgent.lock().await.extend(keys.iter().cloned());
        self.autodub.wake.notify_one();
        Ok(keys)
    }

    /// Webhook "Download" do Radarr/Sonarr: o arquivo que entrou não tem
    /// português → a dublagem é procurada na hora, sem esperar a passada.
    pub async fn autodub_after_import(&self, ev: &Value) {
        let (kind, ids, file) = if !ev["movie"].is_null() {
            (Kind::Movie, ev["movie"]["tmdbId"].as_i64().into_iter().collect::<Vec<_>>(), &ev["movieFile"])
        } else {
            (Kind::Episode, ev["episodes"].as_array().into_iter().flatten().filter_map(|e| e["id"].as_i64()).collect(), &ev["episodeFile"])
        };
        if file.is_null() || self.library_portuguese(file) {
            return;
        }
        for id in ids {
            if let Err(e) = self.autodub_now(kind, id).await {
                warn!("dublagem depois do import: {e:#}");
            }
        }
    }

    /// Webhook "Grab": se o título já tem dublagem guardada (cache) e a
    /// release pega não indica português, tira ela da fila antes de baixar —
    /// evita que um upgrade de qualidade pague o preço de perder a
    /// dublagem (ver `dubcache.rs`). Sem confirmação clara do idioma (parse
    /// falhou), deixa passar: uma regressão rara o autodub conserta depois;
    /// travar um upgrade legítimo à toa é pior.
    pub async fn guard_grab(&self, ev: &Value) {
        let release_title = ev["release"]["releaseTitle"].as_str().unwrap_or_default();
        let Some(download_id) = ev["downloadId"].as_str() else { return };
        let (arr, kind, dub_key, filter) = if !ev["movie"].is_null() {
            let Some(tmdb) = ev["movie"]["tmdbId"].as_i64() else { return };
            let Some(movie_id) = ev["movie"]["id"].as_i64() else { return };
            (self.radarr.as_ref(), Kind::Movie, key(Kind::Movie, tmdb), format!("movieId={movie_id}"))
        } else {
            let Some(ep) = ev["episodes"].as_array().and_then(|a| a.first()) else { return };
            let Some(episode_id) = ep["id"].as_i64() else { return };
            let Some(series_id) = ev["series"]["id"].as_i64() else { return };
            (self.sonarr.as_ref(), Kind::Episode, key(Kind::Episode, episode_id), format!("seriesId={series_id}"))
        };
        let Some(arr) = arr else { return };
        if self.cached_dub(&dub_key).await.is_none() {
            return; // sem dublagem guardada: nada a proteger, upgrade livre
        }
        let has_pt = match arr.parse(release_title).await {
            Ok(p) => {
                let info = if kind == Kind::Movie { &p["parsedMovieInfo"] } else { &p["parsedEpisodeInfo"] };
                info["languages"].as_array().into_iter().flatten().any(|l| l["name"].as_str().is_some_and(|n| n.starts_with("Portuguese")))
            }
            Err(e) => {
                warn!("guarda de dublagem: não confirmei o idioma de \"{release_title}\": {e:#}");
                return;
            }
        };
        if has_pt {
            return; // a release pega também tem português: upgrade legítimo
        }
        let Ok(queue) = arr.queue(&filter).await else { return };
        let Some(qid) = queue.iter().find(|q| q["downloadId"].as_str() == Some(download_id)).and_then(|q| q["id"].as_i64()) else { return };
        if let Err(e) = arr.send_json(Method::DELETE, &format!("queue/{qid}?blocklist=true&removeFromClient=true"), &Value::Null).await {
            warn!("guarda de dublagem: não tirei \"{release_title}\" da fila: {e:#}");
            return;
        }
        warn!("guarda de dublagem: bloqueado \"{release_title}\" (sem português) — o título já tem dublagem guardada");
    }

    /// O que a dublagem automática sabe de cada título (para conferir).
    pub async fn autodub_state(&self) -> Value {
        let state = self.autodub.state.lock().await.clone().unwrap_or_default();
        let mut out = serde_json::Map::new();
        for (k, e) in state {
            out.insert(k, serde_json::json!({ "next": e.next, "note": e.note, "reason": e.reason, "failed": e.failed.len() }));
        }
        // as chaves antes: `mux_status` também trava a lista
        let jobs: Vec<(Kind, i64)> = self.muxes.lock().await.keys().copied().collect();
        for (kind, id) in jobs {
            if let Some(m) = self.mux_status(kind, id).await.filter(|m| m["auto"] == true) {
                out.entry(key(kind, id)).or_insert_with(|| serde_json::json!({})).as_object_mut().unwrap().insert("job".into(), m);
            }
        }
        Value::Object(out)
    }

    async fn load_autodub(&self) {
        let mut st = self.autodub.state.lock().await;
        if st.is_some() {
            return;
        }
        let path = self.streamer().map(|s| s.state_dir.join(STATE_FILE));
        *st = Some(path.ok().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default());
    }

    async fn save_autodub(&self) {
        let Ok(streamer) = self.streamer() else { return };
        let Some(state) = self.autodub.state.lock().await.clone() else { return };
        let path = streamer.state_dir.join(STATE_FILE);
        crate::disk::save_json_or_warn(&path, &state).await;
    }

    async fn entry(&self, k: &str) -> Entry {
        self.autodub.state.lock().await.as_ref().and_then(|s| s.get(k).cloned()).unwrap_or_default()
    }

    async fn set_entry(&self, k: &str, e: Option<Entry>) {
        if let Some(s) = self.autodub.state.lock().await.as_mut() {
            match e {
                Some(e) => s.insert(k.to_owned(), e),
                None => s.remove(k),
            };
        }
        self.save_autodub().await;
    }

    /// Uma passada: os pedidos na hora primeiro, depois o resto (com o site ocioso).
    async fn autodub_sweep(self: &Arc<Self>) -> Result<()> {
        let mut items = self.without_portuguese().await?;
        let urgent: HashSet<String> = std::mem::take(&mut *self.autodub.urgent.lock().await).into_iter().collect();
        items.sort_by_key(|i| !urgent.contains(&i.key()));
        let lacking: HashSet<String> = items.iter().map(Item::key).collect();
        // o que já tem português (dublado aqui ou por outro caminho) sai do estado
        if let Some(s) = self.autodub.state.lock().await.as_mut() {
            s.retain(|k, _| lacking.contains(k));
        }
        let mut searches = 0;
        for item in items {
            let k = item.key();
            let now_please = urgent.contains(&k);
            if !now_please && (searches >= MAX_SEARCHES || self.entry(&k).await.next > now()) {
                continue;
            }
            if !now_please {
                while self.dht.idle_for() < QUIET {
                    // um pedido na hora não espera a fila
                    if !self.autodub.urgent.lock().await.is_empty() {
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            }
            if searches > 0 {
                tokio::time::sleep(PAUSE).await;
            }
            searches += 1;
            // uma sonda por título, com a pausa acima: o Radarr/Sonarr podem não
            // ter lido a faixa PT que o arquivo tem
            if self.probe_portuguese(&item).await == Some(true) {
                info!("{}: o ffprobe achou áudio em português (o Radarr/Sonarr não) — conta como dublado", item.title);
                self.set_entry(&k, None).await;
                continue;
            }
            self.dub_one(&item).await;
        }
        Ok(())
    }

    /// Tenta reaproveitar a dublagem já guardada no cache (de uma junção
    /// anterior), resincronizando-a contra o vídeo atual — mesma sincronia e
    /// junção do "Juntar dublagem", sem buscar nem baixar nada de fora.
    async fn try_cached_dub(&self, item: &Item) -> Result<()> {
        let (_, audio) = self.cached_dub(&item.key()).await.context("sem dublagem em cache")?;
        let host = self.cfg.host_path(&item.path);
        if !host.exists() {
            bail!("arquivo da biblioteca ausente no disco");
        }
        if !audio.exists() {
            bail!("arquivo do cache ausente no disco");
        }
        let (v, d) = (self.probe_file(&host).await?, self.probe_file(&audio).await?);
        let (pt, dtrack, vtrack) = pick_tracks(&v.tracks, &d.tracks)?;
        let sync = self.check_sync(&host, &v, vtrack, &audio, &d, dtrack, pt).await?;
        let pt_track = d.tracks.iter().find(|t| t.n == pt).cloned().context("faixa da dublagem sumiu")?;
        let out = self.join(&item.target.label(), (&host, &v), (&audio, &d), &pt_track, &sync).await?;
        let imported = match item.target {
            Target::Movie { .. } => self.import_joined(item.target, &item.title, Some(item.file_id), &out).await,
            Target::Episode { .. } => self.import_episode(item.target, &item.title, Some(item.file_id), &out).await,
        };
        if let Some(dir) = out.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
        imported
    }

    /// Procura e embute a dublagem de um título; anota o resultado.
    async fn dub_one(self: &Arc<Self>, item: &Item) {
        let k = item.key();
        if self.cached_dub(&k).await.is_some() {
            match self.try_cached_dub(item).await {
                Ok(()) => {
                    info!("{}: dublagem reaproveitada do cache (sem buscar nos indexadores)", item.title);
                    return self.set_entry(&k, None).await;
                }
                Err(e) => warn!("{}: dublagem em cache não serviu: {e:#}", item.title),
            }
        }
        let mut entry = self.entry(&k).await;
        let t = now();
        entry.failed.retain(|_, at| t - *at < FORGET_FAILED);
        let dubs = match self.dub_sources(item.kind(), item.arr_id).await {
            Ok(d) => d,
            Err(e) => {
                warn!("{}: busca de dublagem: {e:#}", item.title);
                entry.next = t + 6 * 3600;
                entry.note = format!("a busca falhou: {e:#}");
                entry.reason = Some(Reason::Other);
                return self.set_entry(&k, Some(entry)).await;
            }
        };
        let fresh: Vec<_> = dubs.list.into_iter().filter(|c| !entry.failed.contains_key(&c.guid)).collect();
        if fresh.is_empty() {
            nothing_found(&mut entry, t, dubs.coverage);
            info!("{}: {}", item.title, entry.note);
            return self.set_entry(&k, Some(entry)).await;
        }
        let host = self.cfg.host_path(&item.path);
        // o Radarr/Sonarr ainda lista um arquivo que não está mais no disco: não é
        // culpa das dublagens, que não podem ficar marcadas como falhas por 30 dias
        if !host.exists() {
            warn!("{}: o arquivo da biblioteca não está no disco ({})", item.title, host.display());
            entry.next = now() + 6 * 3600;
            entry.note = "arquivo da biblioteca ausente no disco".into();
            entry.reason = Some(Reason::Other);
            return self.set_entry(&k, Some(entry)).await;
        }
        let (mut last, mut reason) = (String::new(), Reason::Other);
        for c in fresh.iter().take(MAX_TRIES) {
            // espaço para a dublagem e para o arquivo juntado (do tamanho do da biblioteca)
            let need = c.size + std::fs::metadata(&host).map(|m| m.len()).unwrap_or(0) + (5 << 30);
            let dir = self.cfg.stream.as_ref().map(|s| s.download_dir.clone());
            if let Some(d) = dir
                && crate::disk::usage(&d).is_ok_and(|u| u.avail < need)
            {
                (last, reason) = ("pouco espaço em disco".into(), Reason::Other);
                break;
            }
            let library = LibraryVideo { file: host.clone(), file_id: item.file_id, inode: crate::disk::file_id(&host).map(|f| f.inode) };
            let job = match self.start_dub(item.target, item.title.clone(), library, c).await {
                Ok(j) => j,
                Err(e) => {
                    (last, reason) = (format!("{}: {e:#}", c.title), Reason::Other);
                    warn!("{}: dublagem {last}", item.title);
                    entry.failed.insert(c.guid.clone(), now());
                    continue;
                }
            };
            while job.active() {
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
            if job.step() == Step::Done {
                info!("{}: dublagem embutida ({})", item.title, c.title);
                return self.set_entry(&k, None).await;
            }
            let error = job.error().unwrap_or_default();
            (last, reason) = (format!("{}: {error}", c.title), failed_reason(&error));
            entry.failed.insert(c.guid.clone(), now());
            // a tentativa que falhou não deixa downloads para trás
            let _ = self.cancel_mux(item.target.key().0, item.target.key().1).await;
        }
        entry.next = now() + RETRY_FAILED;
        entry.note = format!("nenhuma dublagem serviu; a última: {last}");
        entry.reason = Some(reason);
        self.set_entry(&k, Some(entry)).await;
    }
}

/// Nenhuma dublagem nova: com tudo conferido, "nenhuma" (2 dias); com faixas
/// pendentes ou versões sem parse, "não sei" (1 h).
fn nothing_found(entry: &mut Entry, t: i64, coverage: crate::stream::Coverage) {
    if coverage.unsure() {
        entry.next = t + RETRY_PENDING;
        entry.note = coverage.note();
        entry.reason = Some(unsure_reason(&coverage));
        return;
    }
    entry.next = t + RETRY_NOTHING;
    entry.note = "nenhuma dublagem nas fontes".into();
    entry.reason = Some(Reason::NoSource);
}

/// O "não sei" mais forte primeiro, na ordem da `note`.
fn unsure_reason(c: &crate::stream::Coverage) -> Reason {
    if c.pending > 0 {
        Reason::PendingTracks
    } else if c.unparsed > 0 {
        Reason::ParseFailed
    } else {
        Reason::DhtDown
    }
}

/// Dublagem baixada que não entrou: parada (`mux::wait_or_stall`) ou não
/// serviu (sincronia, faixas, import).
fn failed_reason(error: &str) -> Reason {
    if error.contains("ninguém compartilhando") { Reason::NoSeeders } else { Reason::SyncFailed }
}

pub async fn run(orch: Arc<Orchestrator>) {
    if orch.streamer().is_err() {
        return;
    }
    orch.load_autodub().await;
    // deixa o resto subir (retomadas, vitrine) antes da primeira passada
    tokio::time::sleep(Duration::from_secs(120)).await;
    loop {
        if let Err(e) = orch.autodub_sweep().await {
            warn!("dublagem automática: {e:#}");
        }
        // pedido feito durante a passada: outra na hora
        if !orch.autodub.urgent.lock().await.is_empty() {
            continue;
        }
        tokio::select! {
            _ = tokio::time::sleep(SWEEP) => {}
            _ = orch.autodub.wake.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn portuguese_by_name_or_by_track() {
        assert!(has_portuguese(&json!({ "languages": [{ "name": "Portuguese (Brazil)" }] })));
        assert!(has_portuguese(&json!({ "languages": [{ "name": "English" }], "mediaInfo": { "audioLanguages": "eng/por" } })));
        assert!(!has_portuguese(&json!({ "languages": [{ "name": "English" }], "mediaInfo": { "audioLanguages": "eng" } })));
        assert!(!has_portuguese(&json!({ "languages": [], "mediaInfo": { "audioLanguages": "" } })));
        // o webhook manda a lista
        assert!(has_portuguese(&json!({ "languages": [{ "name": "English" }], "mediaInfo": { "audioLanguages": ["eng", "por"] } })));
        assert!(!has_portuguese(&json!({ "languages": [{ "name": "English" }], "mediaInfo": { "audioLanguages": ["eng"] } })));
    }

    #[test]
    fn pending_tracks_are_not_nothing() {
        use crate::stream::Coverage;
        let mut e = Entry::default();
        nothing_found(&mut e, 1000, Coverage { asked: 65, pending: 51, ..Coverage::default() });
        assert_eq!((e.next, e.note.as_str()), (1000 + 3600, "faixas pendentes: 14 de 65 consultadas"));
        nothing_found(&mut e, 1000, Coverage { asked: 65, pending: 0, ..Coverage::default() });
        assert_eq!((e.next, e.note.as_str()), (1000 + RETRY_NOTHING, "nenhuma dublagem nas fontes"));
        // filme ou série que não é anime: sem consulta de faixas, como antes
        nothing_found(&mut e, 1000, Coverage::default());
        assert_eq!(e.note, "nenhuma dublagem nas fontes");
    }

    #[test]
    fn failed_parse_counts_as_unknown() {
        use crate::stream::Coverage;
        let mut e = Entry::default();
        nothing_found(&mut e, 1000, Coverage { unparsed: 3, ..Coverage::default() });
        assert_eq!((e.next, e.note.as_str()), (1000 + RETRY_PENDING, "3 versões sem parse do Sonarr/Radarr"));
        nothing_found(&mut e, 1000, Coverage { asked: 10, pending: 2, unparsed: 1, ..Coverage::default() });
        assert_eq!(e.note, "faixas pendentes: 8 de 10 consultadas; 1 versões sem parse do Sonarr/Radarr");
    }

    #[test]
    fn dht_error_is_unknown_not_nothing() {
        use crate::stream::Coverage;
        let mut e = Entry::default();
        nothing_found(&mut e, 1000, Coverage { dht_failed: true, ..Coverage::default() });
        assert_eq!((e.next, e.note.as_str()), (1000 + RETRY_PENDING, "DHT (bitmagnet) sem resposta"));
    }

    #[test]
    fn reason_codes_for_the_page() {
        use crate::stream::Coverage;
        let mut e = Entry::default();
        let cases = [
            (Coverage { asked: 65, pending: 51, unparsed: 2, dht_failed: true }, Reason::PendingTracks),
            (Coverage { unparsed: 2, dht_failed: true, ..Coverage::default() }, Reason::ParseFailed),
            (Coverage { dht_failed: true, ..Coverage::default() }, Reason::DhtDown),
            (Coverage::default(), Reason::NoSource),
        ];
        for (c, want) in cases {
            nothing_found(&mut e, 1000, c);
            assert_eq!(e.reason, Some(want));
        }
        assert_eq!(failed_reason("o download ficou 20 min parado: ninguém compartilhando"), Reason::NoSeeders);
        assert_eq!(failed_reason("sincronia: sem som em comum"), Reason::SyncFailed);
        // o código sai em snake_case; estado antigo sem o campo ainda lê
        assert_eq!(serde_json::to_value(Reason::PendingTracks).unwrap(), json!("pending_tracks"));
        assert_eq!(serde_json::to_value(Reason::NoSeeders).unwrap(), json!("no_seeders"));
        let old: Entry = serde_json::from_value(json!({ "next": 5, "note": "nenhuma dublagem nas fontes" })).unwrap();
        assert_eq!(old.reason, None);
    }

    #[test]
    fn probe_cache_follows_the_file() {
        let dir = std::env::temp_dir().join(format!("anubis-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ep.mkv");
        std::fs::write(&file, b"abc").unwrap();
        let cache = ProbeCache::default();
        assert_eq!(cache.get(&file), None);
        cache.put(&file, stamp(&file).unwrap(), true);
        assert_eq!(cache.get(&file), Some(true));
        // arquivo trocado (outro tamanho): a sonda antiga não vale
        std::fs::write(&file, b"abcdef").unwrap();
        assert_eq!(cache.get(&file), None);
        // arquivo que sumiu: não sei
        cache.put(&file, stamp(&file).unwrap(), false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(cache.get(&file), None);
    }
}

//! Clientes das APIs que o Anubis orquestra: Sonarr, Radarr, qBittorrent e
//! Jellyfin — o necessário para a limpeza de armazenamento e para a busca.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use reqwest::{Client, RequestBuilder};
pub use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

fn http() -> Result<Client> {
    Ok(Client::builder().timeout(Duration::from_secs(30)).cookie_store(true).build()?)
}

/// Chamadas feitas ao Radarr/Sonarr/qBittorrent/Jellyfin/Bazarr/TMDB desde o
/// início (GET /health) — para medir a carga que o Anubis gera neles.
pub static UPSTREAM_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn counted(req: RequestBuilder) -> RequestBuilder {
    UPSTREAM_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    req
}

/// Tira chaves de um texto de erro: o Prowlarr devolve a URL do indexador, com `apikey=…`.
fn without_keys(text: &str) -> String {
    static KEYS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let keys = KEYS.get_or_init(|| regex::Regex::new(r#"(?i)(api_?key|token|passkey|password)=[^&\\\s"')]+"#).unwrap());
    keys.replace_all(text, "$1=***").into_owned()
}

async fn send<T: DeserializeOwned>(req: RequestBuilder, what: &str) -> Result<T> {
    let res = counted(req).send().await.with_context(|| format!("{what}: sem resposta"))?;
    let status = res.status();
    if !status.is_success() {
        bail!("{what}: HTTP {status}: {}", without_keys(&res.text().await.unwrap_or_default()));
    }
    let body = res.text().await?;
    serde_json::from_str(if body.trim().is_empty() { "null" } else { &body }).with_context(|| format!("{what}: resposta inesperada"))
}

// ---------------------------------------------------------------- Sonarr/Radarr

/// Sonarr e Radarr falam o mesmo "dialeto" (API v3, chave no cabeçalho).
#[derive(Clone)]
pub struct Arr {
    name: &'static str,
    base: String,
    key: String,
    http: Client,
}

impl Arr {
    pub fn new(name: &'static str, base: &str, key: &str) -> Result<Self> {
        Ok(Self { name, base: base.trim_end_matches('/').into(), key: key.into(), http: http()? })
    }

    fn req(&self, method: Method, path: &str) -> RequestBuilder {
        self.http.request(method, format!("{}/api/v3/{path}", self.base)).header("X-Api-Key", &self.key)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        send(self.req(Method::GET, path), &format!("{} GET {path}", self.name)).await
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Series {
    pub id: i64,
    pub title: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeFile {
    pub id: i64,
    pub series_id: i64,
    pub path: String,
    pub date_added: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Episode {
    pub id: i64,
    pub episode_file_id: i64,
    pub season_number: i64,
    pub episode_number: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Movie {
    pub id: i64,
    pub title: String,
    pub year: Option<i64>,
    pub movie_file: Option<MovieFile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MovieFile {
    pub id: i64,
    pub path: String,
    pub date_added: DateTime<Utc>,
}

impl Arr {
    pub async fn series(&self) -> Result<Vec<Series>> {
        self.get("series").await
    }
    pub async fn episode_files(&self, series_id: i64) -> Result<Vec<EpisodeFile>> {
        self.get(&format!("episodefile?seriesId={series_id}")).await
    }
    pub async fn episodes(&self, series_id: i64) -> Result<Vec<Episode>> {
        self.get(&format!("episode?seriesId={series_id}")).await
    }
    pub async fn episodes_raw(&self, series_id: i64) -> Result<Vec<Value>> {
        self.get(&format!("episode?seriesId={series_id}")).await
    }
    pub async fn episode(&self, id: i64) -> Result<Value> {
        self.get(&format!("episode/{id}")).await
    }
    pub async fn episode_file(&self, id: i64) -> Result<Value> {
        self.get(&format!("episodefile/{id}")).await
    }
    pub async fn series_by_id(&self, id: i64) -> Result<Value> {
        self.get(&format!("series/{id}")).await
    }
    /// Sonarr: monitora a série sem mexer nos episódios (um "baixar" de
    /// episódio avulso: o Sonarr só aceita versões de série monitorada).
    pub async fn set_series_monitored(&self, series_id: i64) -> Result<()> {
        let body = json!({ "seriesIds": [series_id], "monitored": true });
        send::<Value>(self.req(Method::PUT, "series/editor").json(&body), &format!("{} monitorar série", self.name)).await?;
        Ok(())
    }
    /// Entrega uma versão pronta (`release/push`): o Sonarr/Radarr julga pelo
    /// perfil e, aprovada, manda ao cliente de download como se a tivesse achado.
    pub async fn push_release(&self, release: &Value) -> Result<Value> {
        let req = self.req(Method::POST, "release/push").json(release).timeout(Duration::from_secs(120));
        send(req, &format!("{} entregar versão", self.name)).await
    }
    /// Liga o monitoramento de episódios (depois do import pelo "assistir agora").
    pub async fn monitor_episodes(&self, ids: &[i64]) -> Result<()> {
        let body = json!({ "episodeIds": ids, "monitored": true });
        send::<Value>(self.req(Method::PUT, "episode/monitor").json(&body), &format!("{} monitorar", self.name)).await?;
        Ok(())
    }
    /// Sonarr: liga/desliga o monitoramento de episódios.
    pub async fn set_episodes_monitored(&self, ids: &[i64], monitored: bool) -> Result<()> {
        let body = json!({ "episodeIds": ids, "monitored": monitored });
        send::<Value>(self.req(Method::PUT, "episode/monitor").json(&body), &format!("{} monitorar", self.name)).await?;
        Ok(())
    }

    /// Sonarr: muda o perfil de qualidade de séries.
    pub async fn set_series_profile(&self, series_ids: &[i64], profile_id: i64) -> Result<()> {
        let body = json!({ "seriesIds": series_ids, "qualityProfileId": profile_id });
        send::<Value>(self.req(Method::PUT, "series/editor").json(&body), &format!("{} mudar perfil", self.name)).await?;
        Ok(())
    }

    /// Radarr: muda o perfil de qualidade de filmes.
    pub async fn set_movie_profile(&self, movie_ids: &[i64], profile_id: i64) -> Result<()> {
        let body = json!({ "movieIds": movie_ids, "qualityProfileId": profile_id });
        send::<Value>(self.req(Method::PUT, "movie/editor").json(&body), &format!("{} mudar perfil", self.name)).await?;
        Ok(())
    }

    /// Sonarr: monitora a série e todos os episódios (a série entrou pelo
    /// "assistir agora", sem monitorar, e agora foi pedida inteira).
    pub async fn monitor_series_all(&self, series_id: i64) -> Result<()> {
        let body = json!({ "series": [{ "id": series_id, "monitored": true }], "monitoringOptions": { "monitor": "all" } });
        send::<Value>(self.req(Method::POST, "seasonpass").json(&body), &format!("{} monitorar série", self.name)).await?;
        Ok(())
    }
    pub async fn movies(&self) -> Result<Vec<Movie>> {
        self.get("movie").await
    }

    /// Busca de metadados (TMDB/TVDB) pelo próprio Radarr/Sonarr.
    pub async fn lookup(&self, what: &str, term: &str) -> Result<Vec<Value>> {
        let term: String = url_encode(term);
        self.get(&format!("{what}/lookup?term={term}")).await
    }

    /// Item já na biblioteca, pelo id externo (`movie?tmdbId=` / `series?tvdbId=`).
    pub async fn find(&self, what: &str, id_param: &str, id: i64) -> Result<Option<Value>> {
        let found: Vec<Value> = self.get(&format!("{what}?{id_param}={id}")).await?;
        Ok(found.into_iter().next())
    }

    pub async fn quality_profile_id(&self, name: &str) -> Result<i64> {
        let profiles: Vec<Value> = self.get("qualityprofile").await?;
        profiles
            .iter()
            .find(|p| p["name"].as_str() == Some(name))
            .and_then(|p| p["id"].as_i64())
            .with_context(|| format!("{}: perfil de qualidade \"{name}\" não existe", self.name))
    }

    /// Adiciona à biblioteca (monitorado) e já manda buscar.
    pub async fn add(&self, what: &str, item: Value) -> Result<Value> {
        send(self.req(Method::POST, what).json(&item), &format!("{} adicionar", self.name)).await
    }

    /// Dispara uma busca (ex.: `{"name":"MoviesSearch","movieIds":[1]}`).
    pub async fn command(&self, body: Value) -> Result<()> {
        send::<Value>(self.req(Method::POST, "command").json(&body), &format!("{} comando", self.name)).await?;
        Ok(())
    }

    pub async fn get_json(&self, path: &str) -> Result<Value> {
        self.get(path).await
    }

    pub async fn send_json(&self, method: Method, path: &str, body: &Value) -> Result<Value> {
        send(self.req(method, path).json(body), &format!("{} {path}", self.name)).await
    }

    /// Testa um indexador (o corpo é o do `GET indexer`). Se passar, o
    /// Radarr/Sonarr tira ele do castigo das falhas na hora. Sites atrás do
    /// Cloudflare levam ~30 s.
    pub async fn test_indexer(&self, indexer: &Value) -> Result<()> {
        let req = self.req(Method::POST, "indexer/test").json(indexer).timeout(Duration::from_secs(120));
        send::<Value>(req, &format!("{} teste do indexador", self.name)).await?;
        Ok(())
    }

    /// Versões encontradas nos indexadores, já com a decisão do Radarr/Sonarr
    /// (`rejected` + motivos). Demora alguns segundos: é uma busca de verdade.
    pub async fn releases(&self, filter: &str) -> Result<Vec<Value>> {
        let req = self.req(Method::GET, &format!("release?{filter}")).timeout(Duration::from_secs(120));
        send(req, &format!("{} versões", self.name)).await
    }

    /// Liga/desliga o monitoramento de um filme.
    pub async fn set_movie_monitored(&self, movie_id: i64, monitored: bool) -> Result<()> {
        let body = json!({ "movieIds": [movie_id], "monitored": monitored });
        send::<Value>(self.req(Method::PUT, "movie/editor").json(&body), &format!("{} monitorar", self.name)).await?;
        Ok(())
    }

    pub async fn movie(&self, id: i64) -> Result<Value> {
        self.get(&format!("movie/{id}")).await
    }

    /// Como o Radarr/Sonarr entende um nome de versão (temporada/episódios,
    /// qualidade, idiomas, formatos personalizados), sem buscar nada.
    pub async fn parse(&self, title: &str) -> Result<Value> {
        self.get(&format!("parse?title={}", url_encode(title))).await
    }

    /// Itens na fila de download (`queue/details?movieId=` / `?seriesId=`).
    pub async fn queue(&self, filter: &str) -> Result<Vec<Value>> {
        self.get(&format!("queue/details?{filter}")).await
    }

    /// Desmarca os episódios (senão o Sonarr baixaria de novo) e apaga o arquivo.
    pub async fn delete_episode_file(&self, file_id: i64, episode_ids: &[i64]) -> Result<()> {
        let what = format!("{} desmonitorar episódios", self.name);
        send::<Value>(self.req(Method::PUT, "episode/monitor").json(&json!({ "episodeIds": episode_ids, "monitored": false })), &what).await?;
        send::<Value>(self.req(Method::DELETE, &format!("episodefile/{file_id}")), &format!("{} apagar episódio {file_id}", self.name)).await?;
        Ok(())
    }

    /// Sonarr: para de acompanhar a série (episódios novos não são buscados).
    pub async fn unmonitor_series(&self, series_id: i64) -> Result<()> {
        let body = json!({ "seriesIds": [series_id], "monitored": false });
        send::<Value>(self.req(Method::PUT, "series/editor").json(&body), &format!("{} desmonitorar série", self.name)).await?;
        Ok(())
    }

    /// Desmarca o filme (senão o Radarr baixaria de novo) e apaga o arquivo.
    pub async fn delete_movie_file(&self, file_id: i64, movie_id: i64) -> Result<()> {
        let what = format!("{} desmonitorar filme", self.name);
        send::<Value>(self.req(Method::PUT, "movie/editor").json(&json!({ "movieIds": [movie_id], "monitored": false })), &what).await?;
        send::<Value>(self.req(Method::DELETE, &format!("moviefile/{file_id}")), &format!("{} apagar filme {file_id}", self.name)).await?;
        Ok(())
    }
}

/// Codifica um termo de busca para a query string.
pub(crate) fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---------------------------------------------------------------- Bazarr

pub struct Bazarr {
    base: String,
    key: String,
    http: Client,
}

impl Bazarr {
    pub fn new(base: &str, key: &str) -> Result<Self> {
        Ok(Self { base: base.trim_end_matches('/').into(), key: key.into(), http: http()? })
    }

    pub async fn profiles(&self) -> Result<Vec<Value>> {
        send(self.http.get(format!("{}/api/system/languages/profiles", self.base)).header("X-API-KEY", &self.key), "Bazarr perfis").await
    }

    /// Grava configurações (o mesmo formulário que a tela do Bazarr usa).
    pub async fn save(&self, form: &[(&str, String)]) -> Result<()> {
        let res = counted(self.http.post(format!("{}/api/system/settings", self.base)).header("X-API-KEY", &self.key).form(form)).send().await.context("Bazarr: sem resposta")?;
        if !res.status().is_success() {
            bail!("Bazarr: HTTP {}", res.status());
        }
        Ok(())
    }

    /// Pede pro Bazarr baixar a legenda em português (Brasil) de um filme
    /// (`movie_id`: id do Radarr) ou de um episódio (`series_episode`:
    /// (id da série, id do episódio) no Sonarr) — uma chamada só, que ele
    /// resolve buscando nos provedores já configurados. `PATCH
    /// movies|episodes/subtitles`, campos e código do idioma ("pb" =
    /// Portuguese (Brazil), ver `custom_lang.py` do Bazarr) conforme a API
    /// oficial dele (`bazarr/api/{movies,episodes}/*_subtitles.py`).
    pub async fn search_portuguese_subtitle(&self, movie_id: Option<i64>, series_episode: Option<(i64, i64)>) -> Result<()> {
        let (path, mut form): (&str, Vec<(&str, String)>) = match (movie_id, series_episode) {
            (Some(radarr_id), None) => ("movies/subtitles", vec![("radarrid", radarr_id.to_string())]),
            (None, Some((series_id, episode_id))) => ("episodes/subtitles", vec![("seriesid", series_id.to_string()), ("episodeid", episode_id.to_string())]),
            _ => bail!("informe o filme ou a série + episódio, não os dois (nem nenhum)"),
        };
        form.extend([("language", "pb".to_owned()), ("forced", "False".to_owned()), ("hi", "False".to_owned())]);
        let res = counted(self.http.patch(format!("{}/api/{path}", self.base)).header("X-API-KEY", &self.key).form(&form)).send().await.context("Bazarr: sem resposta")?;
        if !res.status().is_success() {
            bail!("Bazarr: HTTP {}", res.status());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- TMDB

/// Resultados por busca no Prowlarr: uma página de cada site (o 1337x tem 20
/// por página; pedir mais multiplica as consultas a ele).
pub const ONE_PAGE: u32 = 20;

/// Prowlarr: busca em todos os indexadores de uma vez.
#[derive(Clone)]
pub struct Prowlarr {
    base: String,
    key: String,
    http: Client,
    searches: Arc<Searches>,
    /// indexadores "protegidos" (por nome), buscados à parte com prazo próprio
    slow_names: Arc<Vec<String>>,
    /// uma busca de cada vez nos protegidos (o FlareSolverr tem 1 CPU: três
    /// navegadores juntos estouram os 30 s de cada pedido)
    slow_gate: Arc<tokio::sync::Semaphore>,
}

/// Quanto tempo uma busca já feita (ou em andamento) é reaproveitada.
const SEARCH_TTL: Duration = Duration::from_secs(300);
/// Indexadores protegidos por padrão: passam pelo FlareSolverr (30 s por
/// pedido, três tentativas do Prowlarr = até ~99 s). `[prowlarr]
/// slow_indexers` troca a lista.
pub const DEFAULT_SLOW_INDEXERS: [&str; 1] = ["Comando Torrents (BR)"];
/// Prazo dos indexadores rápidos (respondem em até ~11 s).
pub const FAST_DEADLINE: Duration = Duration::from_secs(20);
/// Prazo dos protegidos, contado do pedido (inclui a fila do `slow_gate`).
pub const SLOW_DEADLINE: Duration = Duration::from_secs(80);
/// Busca sem grupos (livros, ou sem a lista de indexadores): o prazo de antes.
const PLAIN_DEADLINE: Duration = Duration::from_secs(90);
/// A busca em segundo plano espera o Prowlarr além do prazo de quem pediu:
/// a resposta tardia (até ~99 s) fica guardada para o próximo pedido.
const SEARCH_HTTP_TIMEOUT: Duration = Duration::from_secs(150);

/// Os indexadores ligados em dois grupos. `fallback`: sem a lista do
/// Prowlarr, uma busca só em `fast` (vazio = todos) com o prazo antigo.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Groups {
    pub fast: Vec<i64>,
    pub slow: Vec<i64>,
    slow_names: Vec<String>,
    fallback: bool,
}

impl Groups {
    /// Sem a lista de indexadores: busca única em `within` (vazio = todos).
    pub fn fallback(within: &[i64]) -> Self {
        Self { fast: within.to_vec(), fallback: true, ..Self::default() }
    }
}

/// Separa os indexadores ligados (`GET indexer`, só os de `within` se não
/// vazio) em rápidos e protegidos, pelo nome.
pub fn split_indexers(list: &Value, slow: &[String], within: &[i64]) -> Groups {
    let within: std::collections::HashSet<i64> = within.iter().copied().collect();
    let slow: std::collections::HashSet<&str> = slow.iter().map(String::as_str).collect();
    let enabled = list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["enable"] == true)
        .filter_map(|i| Some((i["id"].as_i64()?, i["name"].as_str().unwrap_or_default())))
        .filter(|(id, _)| within.is_empty() || within.contains(id));
    let mut g = Groups::default();
    for (id, name) in enabled {
        if slow.contains(name) {
            g.slow.push(id);
            g.slow_names.push(name.to_owned());
        } else {
            g.fast.push(id);
        }
    }
    g
}

/// Resultado de uma busca nos dois grupos. `partial`: o grupo que ficou de
/// fora (prazo ou erro) — o que faltou é "não sei", nunca "não tem".
#[derive(Debug, Default)]
pub struct Split {
    pub found: Vec<Value>,
    pub partial: Option<String>,
}

/// Junta as respostas dos dois grupos: erro só se os dois falharem.
fn merge_groups(fast: Result<Vec<Value>>, slow: Result<Vec<Value>>, slow_label: &str) -> Result<Split> {
    match (fast, slow) {
        (Ok(mut found), Ok(more)) => {
            found.extend(more);
            Ok(Split { found, partial: None })
        }
        (Ok(found), Err(e)) => {
            tracing::warn!("Prowlarr ({slow_label}): {e:#}; seguindo com os rápidos");
            Ok(Split { found, partial: Some(slow_label.to_owned()) })
        }
        (Err(e), Ok(found)) => {
            tracing::warn!("Prowlarr (rápidos): {e:#}; seguindo com {slow_label}");
            Ok(Split { found, partial: Some("rápidos".to_owned()) })
        }
        (Err(e), Err(_)) => Err(e),
    }
}

type Found = std::result::Result<Arc<Vec<Value>>, String>;
type Outcome = watch::Receiver<Option<Found>>;

struct Flight {
    at: Instant,
    rx: Outcome,
}

/// Buscas no Prowlarr por endereço: quem pede a mesma busca de novo (outro
/// clique, nova tentativa depois de a conexão cair) espera ou reaproveita a
/// resposta em vez de repetir as consultas a todos os indexadores.
#[derive(Default)]
struct Searches(std::sync::Mutex<HashMap<String, Flight>>);

impl Searches {
    /// A busca `url`: a que existe e não venceu, ou uma nova (então devolve
    /// também o emissor, e quem o recebe é quem a faz).
    fn join(&self, url: &str) -> (Outcome, Option<watch::Sender<Option<Found>>>) {
        let mut map = self.0.lock().unwrap();
        map.retain(|_, f| f.at.elapsed() < SEARCH_TTL);
        if let Some(f) = map.get(url) {
            return (f.rx.clone(), None);
        }
        let (tx, rx) = watch::channel(None);
        map.insert(url.to_owned(), Flight { at: Instant::now(), rx: rx.clone() });
        (rx, Some(tx))
    }

    fn drop_one(&self, url: &str) {
        self.0.lock().unwrap().remove(url);
    }

    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

impl Prowlarr {
    /// `slow`: os indexadores protegidos por nome (None = DEFAULT_SLOW_INDEXERS).
    pub fn new(base: &str, key: &str, slow: Option<Vec<String>>) -> Result<Self> {
        let slow = slow.unwrap_or_else(|| DEFAULT_SLOW_INDEXERS.map(String::from).to_vec());
        Ok(Self {
            base: base.trim_end_matches('/').into(),
            key: key.trim().into(),
            http: http()?,
            searches: Arc::default(),
            slow_names: Arc::new(slow),
            slow_gate: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    /// Os grupos de `within` (vazio = todos) a partir da lista `GET indexer`.
    pub fn split(&self, list: &Value, within: &[i64]) -> Groups {
        split_indexers(list, &self.slow_names, within)
    }

    /// Busca `query` nos dois grupos ao mesmo tempo, cada um no seu prazo
    /// (rápidos FAST_DEADLINE, protegidos SLOW_DEADLINE, um de cada vez). O
    /// grupo que estoura fica de fora e marca `partial`; a busca dele segue em
    /// segundo plano e a resposta fica guardada para o próximo pedido.
    pub async fn search_split(&self, query: &str, categories: &[u32], limit: u32, g: &Groups) -> Result<Split> {
        if g.fallback {
            let found = self.search_in(query, categories, limit, &g.fast, PLAIN_DEADLINE).await?;
            return Ok(Split { found, partial: None });
        }
        let fast = self.search_group(query, categories, limit, &g.fast, FAST_DEADLINE, None);
        let slow = self.search_group(query, categories, limit, &g.slow, SLOW_DEADLINE, Some(self.slow_gate.clone()));
        let (fast, slow) = tokio::join!(fast, slow);
        merge_groups(fast, slow, &g.slow_names.join(", "))
    }

    /// Um grupo: sem indexadores, nada a buscar (vazio aqui não é "todos").
    async fn search_group(&self, query: &str, categories: &[u32], limit: u32, ids: &[i64], deadline: Duration, gate: Option<Arc<tokio::sync::Semaphore>>) -> Result<Vec<Value>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        self.search_with(query, categories, limit, ids, deadline, gate).await
    }

    /// Esquece as buscas guardadas (um indexador voltou ou caiu: o que elas
    /// trazem já não vale).
    pub fn forget_searches(&self) {
        self.searches.clear();
    }

    /// Busca por texto nas categorias (o Prowlarr consulta os indexadores ao
    /// mesmo tempo). Cada resultado traz title, guid, size, seeders,
    /// downloadUrl/magnetUrl, indexer. `limit` também é quantas páginas o
    /// Prowlarr pede a cada site (o 1337x tem 20 por página): mais que 20
    /// multiplica as consultas — e o Cloudflare dele bloqueia o IP (erro 1006).
    pub async fn search(&self, query: &str, categories: &[u32], limit: u32) -> Result<Vec<Value>> {
        self.search_in(query, categories, limit, &[], PLAIN_DEADLINE).await
    }

    /// O mesmo, só nesses indexadores (ids do Prowlarr; vazio = todos), com
    /// prazo: passado, desiste (a busca segue em segundo plano).
    pub async fn search_in(&self, query: &str, categories: &[u32], limit: u32, indexers: &[i64], deadline: Duration) -> Result<Vec<Value>> {
        self.search_with(query, categories, limit, indexers, deadline, None).await
    }

    /// `gate`: a busca nova só vai ao Prowlarr com a vez (protegidos); o
    /// prazo de quem pede conta a espera da vez.
    async fn search_with(&self, query: &str, categories: &[u32], limit: u32, indexers: &[i64], deadline: Duration, gate: Option<Arc<tokio::sync::Semaphore>>) -> Result<Vec<Value>> {
        let cats: String = categories.iter().map(|c| format!("&categories={c}")).collect();
        let ids: String = indexers.iter().map(|i| format!("&indexerIds={i}")).collect();
        let url = format!("{}/api/v1/search?query={}&type=search&limit={limit}{cats}{ids}", self.base, url_encode(query));
        let (mut rx, starter) = self.searches.join(&url);
        if let Some(tx) = starter {
            self.spawn_search(url, tx, gate);
        }
        let done = tokio::time::timeout(deadline, rx.wait_for(Option::is_some))
            .await
            .map_err(|_| anyhow::anyhow!("Prowlarr busca: prazo de {} s esgotado (segue em segundo plano)", deadline.as_secs()))?
            .context("Prowlarr busca: interrompida")?;
        match done.as_ref() {
            Some(Ok(found)) => Ok(found.as_ref().clone()),
            Some(Err(e)) => bail!("{e}"),
            None => bail!("Prowlarr busca: sem resultado"),
        }
    }

    /// Faz a busca numa tarefa própria: quem pediu pode desistir (a conexão
    /// do celular cai) sem derrubar a busca, que fica para o próximo pedido.
    /// Falha não é guardada: o próximo pedido tenta de novo. Com `gate`,
    /// espera a vez (protegidos, um de cada vez) e a segura até a resposta.
    fn spawn_search(&self, url: String, tx: watch::Sender<Option<Found>>, gate: Option<Arc<tokio::sync::Semaphore>>) {
        let (http, key, searches) = (self.http.clone(), self.key.clone(), self.searches.clone());
        tokio::spawn(async move {
            let _turn = match gate {
                Some(g) => g.acquire_owned().await.ok(),
                None => None,
            };
            let req = http.get(&url).header("X-Api-Key", &key).timeout(SEARCH_HTTP_TIMEOUT);
            let found = send::<Vec<Value>>(counted(req), "Prowlarr busca").await.map(Arc::new).map_err(|e| format!("{e:#}"));
            if found.is_err() {
                searches.drop_one(&url);
            }
            tx.send_replace(Some(found));
        });
    }

    pub async fn get_json(&self, path: &str) -> Result<Value> {
        send(self.http.get(format!("{}/api/v1/{path}", self.base)).header("X-Api-Key", &self.key), &format!("Prowlarr GET {path}")).await
    }

    /// Testa um indexador (corpo do `GET indexer`); passando, sai do castigo.
    pub async fn test_indexer(&self, indexer: &Value) -> Result<()> {
        let req = self.http.post(format!("{}/api/v1/indexer/test", self.base)).header("X-Api-Key", &self.key).json(indexer);
        send::<Value>(req.timeout(Duration::from_secs(120)), "Prowlarr teste do indexador").await?;
        Ok(())
    }

    /// O indexador bateu o limite de consultas configurado no próprio Prowlarr?
    /// Devolve quanto falta para liberar. A sonda é o `t=caps` da porta Torznab:
    /// o Prowlarr confere castigo e limite antes de tocar o site, e as
    /// capacidades saem da definição — não gasta consulta nem chega ao site.
    pub async fn query_limited(&self, id: i64) -> Result<Option<Duration>> {
        let req = self.http.get(format!("{}/{id}/api?t=caps", self.base)).header("X-Api-Key", &self.key).timeout(Duration::from_secs(10));
        let res = counted(req).send().await.context("Prowlarr caps: sem resposta")?;
        if res.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Ok(None);
        }
        let retry = res.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).map_or(Duration::ZERO, Duration::from_secs);
        Ok(is_query_limit(&res.text().await.unwrap_or_default()).then_some(retry))
    }
}

/// O 429 da porta Torznab é limite de consultas (configurado no Prowlarr) e
/// não castigo por falha ("Indexer is disabled till …").
fn is_query_limit(body: &str) -> bool {
    body.contains("Query Limit")
}

pub struct Tmdb {
    key: String,
    http: Client,
    /// nomes para as buscas (PT, inglês, romaji) por caminho, com a hora
    names: std::sync::Mutex<HashMap<String, (Instant, Value)>>,
}

/// validade dos nomes guardados (mudam raramente; erro nunca fica guardado)
const NAMES_TTL: Duration = Duration::from_secs(6 * 3600);

impl Tmdb {
    pub fn new(key: &str) -> Result<Self> {
        Ok(Self { key: key.trim().into(), http: http()?, names: Default::default() })
    }

    /// Para os nomes das buscas: a resposta de `path` fica em memória por
    /// `NAMES_TTL`; erro vai para o log (a busca segue sem esse nome) e
    /// não fica guardado.
    pub async fn names(&self, path: &str) -> Option<Value> {
        self.memo(path, self.get(path)).await
    }

    async fn memo(&self, path: &str, fetch: impl Future<Output = Result<Value>>) -> Option<Value> {
        if let Some(v) = self.fresh(path) {
            return Some(v);
        }
        let v = fetch.await.inspect_err(|e| tracing::warn!("{e:#} (a busca segue sem esse nome)")).ok()?;
        let mut names = self.names.lock().unwrap();
        names.retain(|_, (at, _)| at.elapsed() < NAMES_TTL);
        names.insert(path.to_owned(), (Instant::now(), v.clone()));
        Some(v)
    }

    fn fresh(&self, path: &str) -> Option<Value> {
        let names = self.names.lock().unwrap();
        names.get(path).filter(|(at, _)| at.elapsed() < NAMES_TTL).map(|(_, v)| v.clone())
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        let url = format!("https://api.themoviedb.org/3/{path}");
        // "Token de leitura" (v4, um JWT) vai no cabeçalho; a "Chave da API" (v3), na URL
        let req = if self.key.starts_with("eyJ") {
            self.http.get(url).bearer_auth(&self.key)
        } else {
            let sep = if path.contains('?') { '&' } else { '?' };
            self.http.get(format!("{url}{sep}api_key={}", url_encode(&self.key)))
        };
        // o erro do reqwest traz a URL, e a URL traz a chave
        let res = counted(req).send().await.map_err(|e| anyhow::anyhow!("TMDB {path}: sem resposta: {}", e.without_url()))?;
        let status = res.status();
        if !status.is_success() {
            bail!("TMDB {path}: HTTP {status}");
        }
        res.json().await.map_err(|e| anyhow::anyhow!("TMDB {path}: resposta inesperada: {}", e.without_url()))
    }

    /// Id do TMDB de uma série, pelo id do TVDB (o que o Sonarr usa).
    pub async fn tv_id(&self, tvdb: i64) -> Result<Option<i64>> {
        Ok(self.get(&format!("find/{tvdb}?external_source=tvdb_id")).await?["tv_results"][0]["id"].as_i64())
    }
}

// ---------------------------------------------------------------- qBittorrent

/// De onde vem um torrent: link magnet ou o arquivo .torrent.
#[derive(Debug, Clone)]
pub enum TorrentSource {
    Magnet(String),
    File(bytes::Bytes),
}

pub struct QBittorrent {
    base: String,
    user: String,
    password: String,
    http: Client,
}

#[derive(Debug, Deserialize)]
pub struct TorrentInfo {
    pub hash: String,
    pub name: String,
    pub save_path: String,
    /// onde os arquivos estão agora (a pasta do torrent, ou o arquivo)
    #[serde(default)]
    pub content_path: String,
    #[serde(default)]
    pub magnet_uri: String,
    pub progress: f64,
    #[serde(default)]
    pub size: f64,
    /// segundos até terminar (8640000 = "infinito" no qBittorrent)
    #[serde(default)]
    pub eta: i64,
}

#[derive(Debug, Deserialize)]
pub struct TorrentFileInfo {
    /// relativo ao save_path
    pub name: String,
}

impl QBittorrent {
    pub fn new(base: &str, user: &str, password: &str) -> Result<Self> {
        Ok(Self { base: base.trim_end_matches('/').into(), user: user.into(), password: password.into(), http: http()? })
    }

    fn req(&self, method: Method, path: &str) -> RequestBuilder {
        // o qBittorrent confere Referer/Origin contra CSRF
        self.http.request(method, format!("{}/api/v2/{path}", self.base)).header("Referer", &self.base)
    }

    /// Entra e guarda o cookie de sessão (o cliente HTTP mantém os cookies).
    pub async fn login(&self) -> Result<()> {
        let res = self
            .req(Method::POST, "auth/login")
            .form(&[("username", &self.user), ("password", &self.password)]);
        let res = counted(res)
            .send()
            .await
            .context("qBittorrent login: sem resposta")?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        // 204 nas versões novas, "Ok." nas antigas; "Fails." = senha errada
        if !status.is_success() || body.trim() == "Fails." {
            bail!("qBittorrent login recusado (HTTP {status})");
        }
        Ok(())
    }

    pub async fn torrents(&self) -> Result<Vec<TorrentInfo>> {
        send(self.req(Method::GET, "torrents/info"), "qBittorrent torrents").await
    }

    /// Torrents pelos hashes, entrando de novo se a sessão expirou (403) —
    /// sem logar a cada consulta de progresso.
    pub async fn by_hashes(&self, hashes: &[String]) -> Result<Vec<TorrentInfo>> {
        let path = format!("torrents/info?hashes={}", hashes.join("|").to_lowercase());
        let res = counted(self.req(Method::GET, &path)).send().await.context("qBittorrent: sem resposta")?;
        if res.status() == reqwest::StatusCode::FORBIDDEN {
            self.login().await?;
            return send(self.req(Method::GET, &path), "qBittorrent torrents").await;
        }
        let status = res.status();
        if !status.is_success() {
            bail!("qBittorrent torrents: HTTP {status}");
        }
        Ok(res.json().await?)
    }

    /// Estado de todos os torrents por diferença: `rid` 0 traz tudo; os
    /// seguintes, só o que mudou desde a resposta com aquele `rid`.
    pub async fn maindata(&self, rid: u64) -> Result<Value> {
        let path = format!("sync/maindata?rid={rid}");
        let res = counted(self.req(Method::GET, &path)).send().await.context("qBittorrent: sem resposta")?;
        if res.status() == reqwest::StatusCode::FORBIDDEN {
            self.login().await?;
            return send(self.req(Method::GET, &path), "qBittorrent estado").await;
        }
        let status = res.status();
        if !status.is_success() {
            bail!("qBittorrent estado: HTTP {status}");
        }
        Ok(res.json().await?)
    }

    pub async fn files(&self, hash: &str) -> Result<Vec<TorrentFileInfo>> {
        send(self.req(Method::GET, &format!("torrents/files?hash={hash}")), "qBittorrent arquivos").await
    }

    /// Entrega um torrent já baixado para o qBittorrent semear, na mesma pasta
    /// (`NoSubfolder`: os arquivos ficam direto em `save_path`, como o Anubis
    /// gravou). `only_file`: de um pacote, só este arquivo existe — os outros
    /// ficam com prioridade 0 para o qBittorrent não baixá-los.
    pub async fn add_seeding(&self, source: &TorrentSource, save_path: &str, category: &str, hash: Option<&str>, only_file: Option<usize>) -> Result<()> {
        let form = || {
            let f = reqwest::multipart::Form::new()
                .text("savepath", save_path.to_owned())
                .text("category", category.to_owned())
                .text("contentLayout", "NoSubfolder")
                .text("autoTMM", "false");
            match source {
                TorrentSource::Magnet(m) => f.text("urls", m.clone()),
                TorrentSource::File(b) => f.part("torrents", reqwest::multipart::Part::bytes(b.to_vec()).file_name("anubis.torrent")),
            }
        };
        let res = counted(self.req(Method::POST, "torrents/add").multipart(form())).send().await.context("qBittorrent: sem resposta")?;
        let res = if res.status() == reqwest::StatusCode::FORBIDDEN {
            self.login().await?;
            counted(self.req(Method::POST, "torrents/add").multipart(form())).send().await?
        } else {
            res
        };
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if !status.is_success() || body.trim() == "Fails." {
            bail!("qBittorrent recusou o torrent (HTTP {status}: {body})");
        }
        if let (Some(keep), Some(hash)) = (only_file, hash) {
            // magnet: a lista de arquivos só aparece depois dos metadados
            for _ in 0..60 {
                let files = self.files(hash).await.unwrap_or_default();
                if !files.is_empty() {
                    let others: Vec<String> = (0..files.len()).filter(|i| *i != keep).map(|i| i.to_string()).collect();
                    if !others.is_empty() {
                        let form = [("hash", hash.to_owned()), ("id", others.join("|")), ("priority", "0".to_owned())];
                        send::<Value>(self.req(Method::POST, "torrents/filePrio").form(&form), "qBittorrent prioridade").await?;
                    }
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            bail!("o qBittorrent não obteve a lista de arquivos do pacote");
        }
        Ok(())
    }

    /// Prioridade dos arquivos (0 = não baixar): de um pacote, só o livro.
    pub async fn set_file_priority(&self, hash: &str, ids: &[usize], priority: u8) -> Result<()> {
        let ids: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        let form = [("hash", hash.to_owned()), ("id", ids.join("|")), ("priority", priority.to_string())];
        send::<Value>(self.req(Method::POST, "torrents/filePrio").form(&form), "qBittorrent prioridade").await.map(|_| ())
    }

    /// O .torrent de um torrent (qBittorrent 4.5+).
    pub async fn export(&self, hash: &str) -> Result<bytes::Bytes> {
        let res = counted(self.req(Method::GET, &format!("torrents/export?hash={}", hash.to_lowercase()))).send().await.context("qBittorrent: sem resposta")?;
        if !res.status().is_success() {
            bail!("qBittorrent exportar: HTTP {}", res.status());
        }
        let body = res.bytes().await?;
        if body.first() != Some(&b'd') {
            bail!("qBittorrent exportar: não veio um .torrent");
        }
        Ok(body)
    }

    /// Tira o torrent do qBittorrent e deixa os arquivos no disco.
    pub async fn remove_keep_files(&self, hash: &str) -> Result<()> {
        let form = [("hashes", hash.to_lowercase()), ("deleteFiles", "false".into())];
        send::<Value>(self.req(Method::POST, "torrents/delete").form(&form), "qBittorrent tirar").await?;
        Ok(())
    }

    /// Remove os torrents E os dados deles.
    pub async fn delete(&self, hashes: &[String]) -> Result<()> {
        if hashes.is_empty() {
            return Ok(());
        }
        let form = [("hashes", hashes.join("|")), ("deleteFiles", "true".into())];
        send::<Value>(self.req(Method::POST, "torrents/delete").form(&form), "qBittorrent remover").await?;
        Ok(())
    }
}

// ---------------------------------------------------------------- Jellyfin

pub struct Jellyfin {
    base: String,
    key: String,
    http: Client,
    /// usuário cujo progresso o Anubis lê e grava (achado uma vez)
    user: std::sync::OnceLock<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct User {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Items {
    items: Vec<Item>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Session {
    now_playing_item: Option<Item>,
}

impl Jellyfin {
    /// Alguém está assistindo agora (em qualquer aparelho)?
    pub async fn playing(&self) -> Result<bool> {
        let sessions: Vec<Session> = send(self.req(Method::GET, "Sessions"), "Jellyfin sessões").await?;
        Ok(sessions.iter().any(|s| s.now_playing_item.is_some()))
    }

    pub async fn get_json(&self, path: &str) -> Result<Value> {
        send(self.req(Method::GET, path), &format!("Jellyfin {path}")).await
    }

    /// Abre uma sessão de `user` para o aparelho `device` (como um login no
    /// Jellyfin web; o mesmo aparelho substitui a sessão anterior dele).
    /// Devolve (token, id do usuário, id do servidor).
    pub async fn authenticate(&self, user: &str, password: &str, device: &str, device_name: &str) -> Result<(String, String, String)> {
        let auth = format!("MediaBrowser Client=\"Anubis\", Device=\"{device_name}\", DeviceId=\"{device}\", Version=\"{}\"", env!("CARGO_PKG_VERSION"));
        let req = self.http.post(format!("{}/Users/AuthenticateByName", self.base)).header("Authorization", auth).json(&json!({ "Username": user, "Pw": password }));
        let v: Value = send(req, "Jellyfin login").await?;
        let get = |p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_owned).with_context(|| format!("Jellyfin login: resposta sem {p}"));
        Ok((get("/AccessToken")?, get("/User/Id")?, get("/ServerId")?))
    }
    pub fn new(base: &str, key: &str) -> Result<Self> {
        Ok(Self { base: base.trim_end_matches('/').into(), key: key.into(), http: http()?, user: Default::default() })
    }

    fn req(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}/{path}", self.base))
            .header("Authorization", format!("MediaBrowser Token=\"{}\"", self.key))
    }

    /// Id do usuário cujo progresso o Anubis lê e grava: o do login
    /// configurado; sem login, o administrador (ou o primeiro).
    pub async fn user_id(&self, login: Option<&str>) -> Result<String> {
        if let Some(id) = self.user.get() {
            return Ok(id.clone());
        }
        let users = self.get_json("Users").await?;
        let id = users
            .as_array()
            .and_then(|u| {
                let by_name = login.and_then(|n| u.iter().find(|x| x["Name"] == n));
                by_name.or_else(|| u.iter().find(|x| x["Policy"]["IsAdministrator"] == true)).or(u.first())
            })
            .and_then(|u| u["Id"].as_str())
            .context("Jellyfin sem usuário")?
            .to_owned();
        Ok(self.user.get_or_init(|| id).clone())
    }

    /// Episódios de uma série, com o progresso de `user` (`UserData`).
    pub async fn episodes(&self, series: &str, user: &str) -> Result<Vec<Value>> {
        let v = self.get_json(&format!("Shows/{series}/Episodes?userId={user}")).await?;
        Ok(v["Items"].as_array().cloned().unwrap_or_default())
    }

    pub async fn user_data(&self, item: &str, user: &str) -> Result<Value> {
        self.get_json(&format!("UserItems/{item}/UserData?userId={user}")).await
    }

    /// Marca (ou desmarca) `item` como favorito de `user`.
    pub async fn set_favorite(&self, item: &str, user: &str, on: bool) -> Result<()> {
        let method = if on { Method::POST } else { Method::DELETE };
        send::<Value>(self.req(method, &format!("UserFavoriteItems/{item}?userId={user}")), "Jellyfin favorito").await?;
        Ok(())
    }

    /// Grava o progresso de `user` em `item` (só os campos enviados mudam).
    pub async fn set_user_data(&self, item: &str, user: &str, data: &Value) -> Result<()> {
        send::<Value>(self.req(Method::POST, &format!("UserItems/{item}/UserData?userId={user}")).json(data), "Jellyfin gravar progresso").await?;
        Ok(())
    }

    /// Pede ao Jellyfin para varrer a biblioteca onde entrou `arr_path` (o
    /// caminho como o Radarr/Sonarr o vê, ex. "/data/media/series/Vox"). A
    /// biblioteca é a de pasta com o mesmo nome ("/media/series"); sem
    /// nenhuma, varre todas. O Jellyfin não vigia pasta que estava vazia
    /// quando ele subiu, então a primeira série de uma biblioteca só entrava
    /// na varredura agendada.
    pub async fn refresh_library_of(&self, arr_path: &str) -> Result<()> {
        let folders = self.get_json("Library/VirtualFolders").await?;
        let hit = folders.as_array().into_iter().flatten().find(|f| {
            f["Locations"].as_array().into_iter().flatten().filter_map(Value::as_str).any(|loc| {
                let name = loc.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
                !name.is_empty() && format!("{}/", arr_path.trim_end_matches('/')).contains(&format!("/{name}/"))
            })
        });
        let path = match hit.and_then(|f| f["ItemId"].as_str()) {
            Some(id) => format!("Items/{id}/Refresh?Recursive=true&MetadataRefreshMode=Default&ImageRefreshMode=Default"),
            None => "Library/Refresh".to_owned(),
        };
        let res = self.req(Method::POST, &path).send().await.context("Jellyfin varrer biblioteca")?;
        if !res.status().is_success() {
            bail!("Jellyfin varrer biblioteca: HTTP {}", res.status());
        }
        Ok(())
    }

    /// Caminhos (como o Jellyfin os vê) do que está tocando agora ou pela
    /// metade para qualquer usuário.
    pub async fn watching(&self) -> Result<Vec<String>> {
        let mut paths = Vec::new();
        let sessions: Vec<Session> = send(self.req(Method::GET, "Sessions"), "Jellyfin sessões").await?;
        paths.extend(sessions.into_iter().filter_map(|s| s.now_playing_item?.path));
        let users: Vec<User> = send(self.req(Method::GET, "Users"), "Jellyfin usuários").await?;
        for u in users {
            let path = format!("UserItems/Resume?userId={}&fields=Path&mediaTypes=Video&limit=500", u.id);
            let items: Items = send(self.req(Method::GET, &path), "Jellyfin em andamento").await?;
            paths.extend(items.items.into_iter().filter_map(|i| i.path));
        }
        Ok(paths)
    }

    /// Caminhos (como o Jellyfin os vê) dos vídeos que algum usuário já
    /// marcou como assistidos (o player do Anubis marca aos 90 %).
    pub async fn played(&self) -> Result<Vec<String>> {
        let users: Vec<User> = send(self.req(Method::GET, "Users"), "Jellyfin usuários").await?;
        let mut paths = Vec::new();
        for u in users {
            let path = format!("Items?userId={}&Recursive=true&IncludeItemTypes=Movie,Episode&Filters=IsPlayed&Fields=Path&EnableTotalRecordCount=false", u.id);
            let items: Items = send(self.req(Method::GET, &path), "Jellyfin assistidos").await?;
            paths.extend(items.items.into_iter().filter_map(|i| i.path));
        }
        Ok(paths)
    }

    /// Id do item (filme ou série) cuja pasta é `folder` (caminho do Jellyfin).
    pub async fn find_item(&self, kind: &str, title: &str, folder: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct It {
            id: String,
            path: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Its {
            items: Vec<It>,
        }
        let path = format!("Items?Recursive=true&IncludeItemTypes={kind}&Fields=Path&SearchTerm={}", url_encode(title));
        let found: Its = send(self.req(Method::GET, &path), "Jellyfin buscar item").await?;
        let folder = folder.trim_end_matches('/');
        Ok(found
            .items
            .into_iter()
            .find(|i| i.path.as_deref().is_some_and(|p| p == folder || p.starts_with(&format!("{folder}/"))))
            .map(|i| i.id))
    }

    /// Avisa o Jellyfin de arquivos apagados: atualização pontual, sem varrer
    /// a biblioteca. (O Radarr/Sonarr não avisam quando a exclusão vem pela
    /// API deles — confirmado no teste de 2026-09-27.)
    pub async fn notify_deleted(&self, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let updates: Vec<Value> = paths.iter().map(|p| json!({ "Path": p, "UpdateType": "Deleted" })).collect();
        send::<Value>(self.req(Method::POST, "Library/Media/Updated").json(&json!({ "Updates": updates })), "Jellyfin atualizar").await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prowlarr de mentira: responde `[]` depois de `delay` e conta quantas
    /// buscas ficaram abertas ao mesmo tempo (o máximo).
    async fn fake_prowlarr(delay: Duration) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (open, max) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let peak = max.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (open, max) = (open.clone(), max.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    max.fetch_max(open.fetch_add(1, SeqCst) + 1, SeqCst);
                    tokio::time::sleep(delay).await;
                    open.fetch_sub(1, SeqCst);
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n[]").await;
                });
            }
        });
        (base, peak)
    }

    #[tokio::test]
    async fn tmdb_names_cache_hit_miss_and_error() {
        let t = Tmdb::new("chave").unwrap();
        let path = "tv/1?language=pt-BR";
        // erro: nada guardado, a próxima consulta vai de novo
        assert_eq!(t.memo(path, async { Err(anyhow::anyhow!("TMDB {path}: HTTP 500")) }).await, None);
        assert!(t.fresh(path).is_none());
        // falta: consulta e guarda
        assert_eq!(t.memo(path, async { Ok(json!({ "name": "Frieren" })) }).await, Some(json!({ "name": "Frieren" })));
        // acerto: a consulta nem roda
        let hit = t.memo(path, async { panic!("não devia consultar") }).await;
        assert_eq!(hit, Some(json!({ "name": "Frieren" })));
        // vencido: consulta de novo
        let old = Instant::now().checked_sub(NAMES_TTL + Duration::from_secs(1)).unwrap();
        t.names.lock().unwrap().insert(path.to_owned(), (old, json!({ "name": "velho" })));
        assert_eq!(t.memo(path, async { Ok(json!({ "name": "novo" })) }).await, Some(json!({ "name": "novo" })));
    }

    #[test]
    fn slow_indexers_are_split_by_name() {
        let list = serde_json::json!([
            { "id": 2, "name": "Nyaa.si", "enable": true },
            { "id": 3, "name": "Comando Torrents (BR)", "enable": true },
            { "id": 5, "name": "BluDV (BR)", "enable": false },
            { "id": 7, "name": "The Pirate Bay", "enable": true },
        ]);
        let slow = DEFAULT_SLOW_INDEXERS.map(String::from).to_vec();
        let g = split_indexers(&list, &slow, &[]);
        assert_eq!((g.fast.as_slice(), g.slow.as_slice()), (&[2, 7][..], &[3][..]));
        assert_eq!(g.slow_names, ["Comando Torrents (BR)"]);
        // só os de `within` (o romaji vai só aos de fora: sem protegidos)
        let g = split_indexers(&list, &slow, &[2]);
        assert_eq!((g.fast.as_slice(), g.slow.is_empty()), (&[2][..], true));
        // override pela config
        let g = split_indexers(&list, &["The Pirate Bay".to_owned()], &[]);
        assert_eq!((g.fast.as_slice(), g.slow.as_slice()), (&[2, 3][..], &[7][..]));
    }

    #[test]
    fn deadlines_differ_by_group() {
        assert_eq!((FAST_DEADLINE.as_secs(), SLOW_DEADLINE.as_secs()), (20, 80));
        assert!(SEARCH_HTTP_TIMEOUT > SLOW_DEADLINE + Duration::from_secs(19), "a resposta tardia (~99 s) ainda é guardada");
    }

    #[test]
    fn a_failed_group_makes_a_partial_result() {
        let hit = || Ok(vec![serde_json::json!({ "guid": "a" })]);
        let late = || Err(anyhow::anyhow!("prazo"));
        let s = merge_groups(hit(), late(), "Comando Torrents (BR)").unwrap();
        assert_eq!((s.found.len(), s.partial.as_deref()), (1, Some("Comando Torrents (BR)")));
        let s = merge_groups(late(), hit(), "Comando Torrents (BR)").unwrap();
        assert_eq!(s.partial.as_deref(), Some("rápidos"));
        assert!(merge_groups(hit(), hit(), "x").unwrap().partial.is_none());
        assert!(merge_groups(late(), late(), "x").is_err());
    }

    #[tokio::test]
    async fn late_search_gives_up_but_fills_the_cache() {
        let (base, _) = fake_prowlarr(Duration::from_millis(300)).await;
        let p = Prowlarr::new(&base, "k", None).unwrap();
        let err = p.search_in("lazarus s01", &[], 20, &[3], Duration::from_millis(50)).await.unwrap_err();
        assert!(format!("{err:#}").contains("prazo"), "{err:#}");
        // a busca seguiu em segundo plano: o próximo pedido pega a guardada na hora
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(p.search_in("lazarus s01", &[], 20, &[3], Duration::from_millis(50)).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn protected_searches_go_one_at_a_time() {
        let (base, peak) = fake_prowlarr(Duration::from_millis(100)).await;
        let p = Prowlarr::new(&base, "k", None).unwrap();
        let g = Groups { fast: vec![], slow: vec![3], slow_names: vec!["Comando Torrents (BR)".into()], fallback: false };
        let (a, b, c) = tokio::join!(p.search_split("a", &[], 20, &g), p.search_split("b", &[], 20, &g), p.search_split("c", &[], 20, &g));
        assert!(a.unwrap().partial.is_none() && b.unwrap().partial.is_none() && c.unwrap().partial.is_none());
        assert_eq!(peak.load(std::sync::atomic::Ordering::SeqCst), 1);
        // os rápidos vão juntos
        let g = Groups { fast: vec![2], ..Groups::default() };
        let _ = tokio::join!(p.search_split("d", &[], 20, &g), p.search_split("e", &[], 20, &g), p.search_split("f", &[], 20, &g));
        assert_eq!(peak.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// As duas mensagens de 429 da porta Torznab do Prowlarr (v2.6.5).
    /// A segunda busca igual espera a primeira; depois de esquecer, começa outra.
    #[test]
    fn same_search_is_shared_until_forgotten() {
        let s = Searches::default();
        let (_rx, first) = s.join("a");
        assert!(first.is_some());
        assert!(s.join("a").1.is_none());
        assert!(s.join("b").1.is_some());
        s.drop_one("a");
        assert!(s.join("a").1.is_some());
        s.clear();
        assert!(s.join("b").1.is_some());
    }

    #[test]
    fn query_limit_is_not_a_failure_penalty() {
        assert!(is_query_limit(r#"<error code="429" description="User configurable Indexer Query Limit of 1 in last 1 hour(s) reached." />"#));
        assert!(!is_query_limit(r#"<error code="429" description="Indexer is disabled till 10/28/2026 03:05:11 due to recent failures." />"#));
    }

    #[test]
    fn keys_in_urls_are_hidden_in_error_text() {
        let raw = r#"Unable to connect to indexer: http://torrent-indexer:7006/indexers/comando?apikey=abc123&q=loki "https://x.test/t?token=zzz""#;
        let clean = without_keys(raw);
        assert!(!clean.contains("abc123") && !clean.contains("zzz"));
        assert!(clean.contains("apikey=***&q=loki"));
        assert_eq!(without_keys("sem chave nenhuma"), "sem chave nenhuma");
    }

    /// O Radarr/Sonarr devolvem o erro em JSON, com o `&` da URL escrito `\u0026`:
    /// o `6` grudado no `apikey` não deixava a chave ser reconhecida.
    #[test]
    fn keys_after_any_separator_are_hidden() {
        for raw in [
            "http://prowlarr:9696/1/api?apikey=SEGREDO1",
            "http://prowlarr:9696/1/api?t=caps&apikey=SEGREDO1",
            "http://prowlarr:9696/1/api?t=caps&amp;apikey=SEGREDO1",
            r#"[{"errorMessage":"http://prowlarr:9696/1/api?t=caps&apikey=SEGREDO1"}]"#,
            "http://prowlarr:9696/1/api?t=caps%26apikey=SEGREDO1",
            r#"{"errorMessage":"http://prowlarr:9696/1/api?t=caps\u0026apikey=SEGREDO1\u0026x=1"}"#,
            "http://x.test/t?api_key=SEGREDO1",
            "http://x.test/t?q=a&token=SEGREDO1",
            r"http://x.test/t?q=a&passkey=SEGREDO1",
            "login falhou: password=SEGREDO1",
        ] {
            let clean = without_keys(raw);
            assert!(!clean.contains("SEGREDO1"), "chave à mostra: {clean}");
            assert!(clean.contains("=***"), "sem o marcador: {clean}");
        }
    }
}

//! "Juntar dublagem": o vídeo de uma versão (em qualquer idioma) com o áudio
//! em PT-BR de outra. Só pela dublagem automática (`autodub`): o vídeo é o
//! arquivo que já está na biblioteca (filme ou episódio) e só a dublagem é
//! baixada. (O pedido avulso de duas versões, `POST /mux`, foi removido.)
//!
//! 1. As versões vêm da mesma busca do "assistir".
//! 2. O Anubis baixa com o librqbit só o vídeo de cada torrent (num pacote de
//!    temporada, só o episódio). Download parado por `STALL`: desiste.
//! 3. Sincronia: em três pontos do filme, procura onde o áudio da dublagem cai
//!    no áudio do vídeo (música e efeitos são os mesmos; a dublagem troca só
//!    as vozes). A mesma distância nos pontos é um atraso fixo, que o ffmpeg
//!    corrige. Se a duração indica outra velocidade (25 × 23,976 quadros/s), a
//!    dublagem é ajustada e conferida de novo. Nada bate (cortes diferentes:
//!    versão estendida, cena a mais): não junta, e diz por quê.
//! 4. Junta com o ffmpeg (vídeo copiado; áudio PT-BR primeiro, o original
//!    depois) e entrega ao Radarr/Sonarr pelo import manual, com o idioma
//!    marcado; no lugar do arquivo da biblioteca, quando é ele o vídeo (e o
//!    torrent que o semeava sai, se não semeia mais nada da biblioteca).
//!    Vídeo sem legenda em português e dublagem com uma: ela entra junto,
//!    com os tempos acertados pelo mesmo atraso e velocidade do áudio.
//! 5. Apaga os downloads.

use crate::orchestrator::Orchestrator;
use crate::search::Kind;
use crate::syncscan::{Probe, Segment};
use crate::services::{Method, TorrentSource, url_encode};
use crate::stream::{Candidate, folder_name, video_file};
use anyhow::{Context, Result, bail};
use librqbit::ManagedTorrent;
use librqbit::api::TorrentIdOrHash;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::process::Command;
use tracing::{info, warn};

const JOBS_FILE: &str = "juntar.json";
/// quadros de envelope por segundo (10 ms cada)
pub(crate) const FPS: usize = 100;
/// taxa do áudio analisado (mono)
const RATE: usize = 8000;
/// trecho da dublagem comparado em cada ponto, e quanto procurar para cada lado
const PROBE_SECS: f64 = 120.0;
const SEARCH_SECS: f64 = 60.0;
/// pontos conferidos (fração da duração), longe da abertura e dos créditos
const POINTS: [f64; 3] = [0.2, 0.5, 0.8];
/// pico confiável: medido em áudio real, o trecho certo dá 28–75 e um trecho
/// de outro lugar do filme, 4–5
const MIN_SHARPNESS: f32 = 10.0;
/// diferença máxima entre os pontos para o atraso contar como fixo (s)
pub(crate) const TOLERANCE: f64 = 0.1;
/// quadros por segundo comuns entre versões
const FRAME_RATES: [f64; 3] = [24000.0 / 1001.0, 24.0, 25.0];
/// id do idioma "Portuguese (Brazil)" no Radarr e no Sonarr
const RADARR_PT_BR: i64 = 30;
const SONARR_PT_BR: i64 = 33;
/// download sem avançar por este tempo: ninguém compartilhando
const STALL: Duration = Duration::from_secs(20 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Downloading,
    /// conferindo a sincronia
    Checking,
    Joining,
    Importing,
    Done,
    Failed,
}

/// Uma das duas versões baixadas.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Source {
    title: String,
    info_hash: String,
    magnet: Option<String>,
    torrent_file: Option<PathBuf>,
    folder: PathBuf,
    file_id: usize,
    only_file: bool,
    host_file: PathBuf,
}

/// O que recebe a dublagem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    Movie { tmdb: i64, movie_id: i64 },
    /// ids do Sonarr
    Episode { episode_id: i64, series_id: i64, season: i64, episode: i64 },
}

impl Target {
    /// chave dos pedidos: filme pelo id do TMDB, episódio pelo do Sonarr
    pub fn key(&self) -> (Kind, i64) {
        match *self {
            Target::Movie { tmdb, .. } => (Kind::Movie, tmdb),
            Target::Episode { episode_id, .. } => (Kind::Episode, episode_id),
        }
    }
    fn episode(&self) -> Option<(i64, i64)> {
        match *self {
            Target::Episode { season, episode, .. } => Some((season, episode)),
            Target::Movie { .. } => None,
        }
    }
    /// para nomes de pasta e de container
    pub(crate) fn label(&self) -> String {
        match *self {
            Target::Movie { tmdb, .. } => format!("{tmdb}"),
            Target::Episode { episode_id, .. } => format!("ep{episode_id}"),
        }
    }
}

/// O arquivo da biblioteca usado como vídeo (a dublagem automática).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryVideo {
    /// caminho no host
    pub file: PathBuf,
    /// id do arquivo no Radarr (movieFile) ou no Sonarr (episodeFile)
    pub file_id: i64,
    /// dado do arquivo: o torrent que o semeia sai depois da troca
    pub inode: Option<(u64, u64)>,
}

/// O que é gravado para retomar depois de um reinício.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MuxInfo {
    target: Target,
    title: String,
    /// vídeo baixado, ou (`library`) o que já está na biblioteca
    video: Option<Source>,
    #[serde(default)]
    library: Option<LibraryVideo>,
    audio: Source,
    step: Step,
    error: Option<String>,
}

/// Resultado da conferência de sincronia.
#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    /// segundos a cortar do início da dublagem (negativo: silêncio a
    /// acrescentar) — o do primeiro trecho
    pub offset: f64,
    /// duração da dublagem ÷ duração do vídeo nas cenas em comum (1 = mesma velocidade)
    pub speed: f64,
    /// cada ponto conferido: minuto do filme, atraso medido e nitidez do pico
    pub points: Vec<Point>,
    /// trechos com atrasos diferentes (cortes diferentes, `syncscan`); um só
    /// quando o atraso é fixo
    pub segments: Vec<Segment>,
}

impl SyncReport {
    fn fixed(offset: f64, speed: f64, points: Vec<Point>) -> Self {
        Self { offset, speed, points, segments: vec![Segment { start_video_s: 0.0, offset_s: offset }] }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Point {
    pub minute: f64,
    pub offset: f64,
    pub sharpness: f32,
}

pub struct MuxJob {
    info: StdMutex<MuxInfo>,
    sync: StdMutex<Option<SyncReport>>,
    /// torrents no librqbit (vídeo, dublagem); vazio depois da limpeza
    handles: StdMutex<Vec<Arc<ManagedTorrent>>>,
}

impl MuxJob {
    fn new(info: MuxInfo, handles: Vec<Arc<ManagedTorrent>>) -> Arc<Self> {
        Arc::new(Self { info: StdMutex::new(info), sync: StdMutex::new(None), handles: StdMutex::new(handles) })
    }
    fn info(&self) -> MuxInfo {
        self.info.lock().unwrap().clone()
    }
    fn set(&self, step: Step, error: Option<String>) {
        let mut i = self.info.lock().unwrap();
        i.step = step;
        i.error = error;
    }
    pub fn active(&self) -> bool {
        !matches!(self.info.lock().unwrap().step, Step::Done | Step::Failed)
    }
    pub fn step(&self) -> Step {
        self.info.lock().unwrap().step
    }
    pub fn error(&self) -> Option<String> {
        self.info.lock().unwrap().error.clone()
    }
    fn sources(&self) -> Vec<Source> {
        let i = self.info();
        i.video.into_iter().chain([i.audio]).collect()
    }
}

// ------------------------------------------------------------ sincronia

/// Energia (log da potência média) de um quadro de `hop` amostras, dada a
/// soma dos quadrados.
fn frame_energy(squares: f64, hop: usize) -> f32 {
    (squares / hop as f64 + 1.0).ln() as f32
}

/// Energia do áudio a cada 10 ms.
#[cfg(test)]
fn energy(pcm: &[i16], rate: usize) -> Vec<f32> {
    let hop = rate / FPS;
    pcm.chunks_exact(hop).map(|c| frame_energy(c.iter().map(|&x| f64::from(x).powi(2)).sum(), hop)).collect()
}

/// Envelope de "ataques" do áudio: quanto a energia sobe a cada 10 ms. Batidas,
/// portas, música e efeitos caem nos mesmos lugares na dublagem e no original.
#[cfg(test)]
fn envelope(pcm: &[i16], rate: usize) -> Vec<f32> {
    onsets(&energy(pcm, rate))
}

/// Os ataques de uma série de energia, normalizados (média 0, desvio 1).
pub(crate) fn onsets(energy: &[f32]) -> Vec<f32> {
    let mut onset: Vec<f32> = energy.windows(2).map(|w| (w[1] - w[0]).max(0.0)).collect();
    let n = onset.len().max(1) as f32;
    let mean = onset.iter().sum::<f32>() / n;
    let sd = (onset.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / n).sqrt().max(1e-6);
    onset.iter_mut().for_each(|x| *x = (*x - mean) / sd);
    onset
}

/// Onde `probe` começa dentro de `reference`, em quadros, e a nitidez do pico
/// (quantos desvios-padrão acima das outras posições).
pub(crate) fn locate(reference: &[f32], probe: &[f32]) -> Option<(usize, f32)> {
    let n = reference.len().checked_sub(probe.len())? + 1;
    let scores: Vec<f32> = (0..n).map(|lag| reference[lag..lag + probe.len()].iter().zip(probe).map(|(a, b)| a * b).sum()).collect();
    let (best, peak) = scores.iter().copied().enumerate().max_by(|a, b| a.1.total_cmp(&b.1))?;
    let mean = scores.iter().sum::<f32>() / n as f32;
    let sd = (scores.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / n as f32).sqrt().max(1e-6);
    Some((best, (peak - mean) / sd))
}

/// Velocidades a tentar, dada a razão entre as durações: primeiro a mesma
/// (durações diferem também por créditos e logos), depois as conversões
/// comuns de quadros por segundo próximas da razão.
fn speeds(ratio: f64) -> Vec<f64> {
    let mut other: Vec<f64> = FRAME_RATES
        .iter()
        .flat_map(|a| FRAME_RATES.iter().map(move |b| a / b))
        .filter(|r| (r - 1.0).abs() > 1e-6 && (r - ratio).abs() < 0.01)
        .collect();
    other.sort_by(|a, b| (a - ratio).abs().total_cmp(&(b - ratio).abs()));
    other.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
    std::iter::once(1.0).chain(other).collect()
}

/// O atraso, se os pontos confiáveis concordam: ao menos dois, e nenhum
/// confiável discordando (isso seria um corte diferente entre eles).
fn agree(points: &[Point]) -> Option<f64> {
    let mut good: Vec<f64> = points.iter().filter(|p| p.sharpness >= MIN_SHARPNESS).map(|p| p.offset).collect();
    if good.len() < 2 {
        return None;
    }
    good.sort_by(f64::total_cmp);
    (good[good.len() - 1] - good[0] <= TOLERANCE).then(|| good[good.len() / 2])
}

/// O atraso medido, em palavras: positivo = a cena chega depois na dublagem.
fn describe(offset: f64) -> String {
    if offset.abs() < 0.05 {
        "em sincronia".into()
    } else {
        format!("dublagem {:.2} s {}", offset.abs(), if offset > 0.0 { "atrasada" } else { "adiantada" })
    }
}

/// A série de energia da dublagem no tempo do vídeo: o quadro k do vídeo é o
/// k·`speed` da dublagem (interpolação linear) — o que o `asetrate` fazia.
fn stretch(energy: &[f32], speed: f64) -> Vec<f32> {
    if (speed - 1.0).abs() < 1e-9 {
        return energy.to_vec();
    }
    let n = ((energy.len() as f64 - 1.0) / speed).max(0.0) as usize;
    let at = |x: f64| {
        let (i, f) = (x as usize, (x - x.floor()) as f32);
        energy[i] * (1.0 - f) + energy.get(i + 1).copied().unwrap_or(energy[i]) * f
    };
    (0..n).map(|k| at(k as f64 * speed)).collect()
}

/// Energia a cada 10 ms das faixas comparadas (vídeo e dublagem) e da faixa
/// PT da dublagem (onde cortar), decodificadas uma vez.
pub(crate) struct Energies {
    pub(crate) video: Vec<f32>,
    pub(crate) dub: Vec<f32>,
    pub(crate) pt: Vec<f32>,
}

/// Os três pontos do caminho rápido (`POINTS`), já nos ataques de vídeo e
/// dublagem esticada: trecho de `PROBE_SECS` da dublagem procurado a
/// ±`SEARCH_SECS` no vídeo. Atraso no tempo do vídeo.
fn fast_probes(video: &[f32], dub: &[f32], duration: f64) -> Vec<(f64, Probe)> {
    POINTS.iter().filter_map(|f| crate::syncscan::probe(video, dub, duration * f, PROBE_SECS, 0.0, SEARCH_SECS).map(|p| (duration * f, p))).collect()
}

/// Ponto do relatório: minuto do início do trecho, atraso em segundos da dublagem.
fn point(at: f64, p: &Probe, speed: f64) -> Point {
    Point { minute: at / 60.0, offset: speed * p.offset, sharpness: p.sharpness }
}

/// Há um par de pontos confiáveis que concorda (um degrau, não um corte geral).
fn has_pair(points: &[Point]) -> bool {
    let mut good: Vec<f64> = points.iter().filter(|p| p.sharpness >= MIN_SHARPNESS).map(|p| p.offset).collect();
    good.sort_by(f64::total_cmp);
    good.windows(2).any(|w| w[1] - w[0] <= TOLERANCE)
}

/// A recusa de hoje, com o que cada ponto mediu na mesma velocidade.
fn refusal(points: &[Point]) -> String {
    let seen: Vec<String> =
        points.iter().map(|p| format!("{:.0} min: {}", p.minute, if p.sharpness >= MIN_SHARPNESS { describe(p.offset) } else { "não achou".into() })).collect();
    format!("as duas versões não batem ({}). Provavelmente cortes diferentes (versão estendida, cena a mais) — escolha outra dublagem ou outro vídeo", seen.join("; "))
}

/// A sincronia a partir das energias: caminho rápido (três pontos que
/// concordam, em alguma velocidade, conferidos pela cobertura do detector),
/// senão o detector de saltos na velocidade em que dois pontos concordam (ou
/// na mesma).
pub(crate) fn sync_report(e: &Energies, vdur: f64, ddur: f64) -> Result<SyncReport> {
    sync_counted(e, vdur, ddur).map(|(r, _)| r)
}

/// Como `sync_report`, com quantas janelas o detector mediu.
fn sync_counted(e: &Energies, vdur: f64, ddur: f64) -> Result<(SyncReport, usize)> {
    let video = onsets(&e.video);
    let mut tried = vec![];
    for speed in speeds(ddur / vdur) {
        let fast = fast_probes(&video, &onsets(&stretch(&e.dub, speed)), vdur);
        let points: Vec<Point> = fast.iter().map(|(at, p)| point(*at, p, speed)).collect();
        info!("sincronia (velocidade {speed:.5}): {points:?}");
        if let Some(offset) = agree(&points) {
            return covered(e, &video, vdur, (speed, offset), points, &sharp(fast));
        }
        tried.push((speed, points, fast));
    }
    let why = refusal(&tried[0].1);
    let line: Vec<(f64, f64)> = tried[0].2.iter().filter(|(_, p)| p.sharpness >= MIN_SHARPNESS).map(|(_, p)| (p.at, p.offset)).collect();
    if crate::syncscan::is_line(&line) {
        bail!("{why}; os atrasos crescem em linha: outra velocidade, fora das conhecidas");
    }
    let pick = tried.iter().position(|(_, p, _)| has_pair(p)).unwrap_or(0);
    let (speed, points, fast) = tried.swap_remove(pick);
    scan_jumps(e, &video, vdur, speed, points, &sharp(fast)).map_err(|err| anyhow::anyhow!("{why}; detector de saltos: {err:#}"))
}

/// Os pontos do caminho rápido confiáveis.
fn sharp(fast: Vec<(f64, Probe)>) -> Vec<Probe> {
    fast.into_iter().map(|(_, p)| p).filter(|p| p.sharpness >= MIN_SHARPNESS).collect()
}

/// Os três pontos concordam: a cobertura do detector confere os vãos entre
/// eles (saltos opostos se cancelam). Nada achado = o atraso fixo de sempre.
fn covered(e: &Energies, video: &[f32], vdur: f64, (speed, offset): (f64, f64), points: Vec<Point>, fast: &[Probe]) -> Result<(SyncReport, usize)> {
    let (report, measures) = scan_jumps(e, video, vdur, speed, points.clone(), fast)
        .map_err(|err| anyhow::anyhow!("os três pontos concordam ({}), mas a cobertura do detector de saltos recusou: {err:#}", describe(offset)))?;
    if report.segments.len() > 1 {
        return Ok((report, measures));
    }
    Ok((SyncReport::fixed(offset, speed, points), measures))
}

/// O detector de saltos (`syncscan`) na velocidade `speed`.
fn scan_jumps(e: &Energies, video: &[f32], vdur: f64, speed: f64, points: Vec<Point>, fast: &[Probe]) -> Result<(SyncReport, usize)> {
    let (dub, pt) = (onsets(&stretch(&e.dub, speed)), stretch(&e.pt, speed));
    let signals = crate::syncscan::Signals { video, dub: &dub, pt: &pt };
    let found = crate::syncscan::scan(&signals, fast, vdur)?;
    // atrasos em segundos da dublagem, como o `offset`
    let segments: Vec<Segment> = found.segments.iter().map(|s| Segment { start_video_s: s.start_video_s, offset_s: speed * s.offset_s }).collect();
    if segments.len() > 1 {
        info!("sincronia por trechos (velocidade {speed:.5}, {} medidas confirmadas): {}", found.probes.len(), describe_segments(&segments));
    }
    Ok((SyncReport { offset: segments[0].offset_s, speed, points, segments }, found.measures))
}

/// Os trechos, em palavras (para o registro e os testes).
pub(crate) fn describe_segments(segments: &[Segment]) -> String {
    let list: Vec<String> = segments.iter().map(|s| format!("{:+.2} s desde o min {:.1}", s.offset_s, s.start_video_s / 60.0)).collect();
    list.join("; ")
}

/// Um quadro de 10 ms intercalado (um canal por faixa, s16le): a energia de cada faixa.
fn push_frame(out: &mut [Vec<f32>], chunk: &[u8]) {
    let n = out.len();
    let samples: Vec<i16> = chunk.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    let hop = samples.len() / n.max(1);
    for (ch, e) in out.iter_mut().enumerate() {
        e.push(frame_energy(samples.iter().skip(ch).step_by(n).map(|&x| f64::from(x).powi(2)).sum(), hop));
    }
}

/// Faixas a decodificar, (entrada, faixa) sem repetir, e o canal de cada
/// papel (vídeo, dublagem comparada, PT). A mesma entrada quando o vídeo e a
/// dublagem são o mesmo arquivo (`dubsync`).
fn decode_plan(same_file: bool, vtrack: usize, dtrack: usize, pt: usize) -> (Vec<(usize, usize)>, [usize; 3]) {
    let d = usize::from(!same_file);
    let wanted = [(0, vtrack), (d, dtrack), (d, pt)];
    let mut tracks: Vec<(usize, usize)> = vec![];
    for w in wanted {
        if !tracks.contains(&w) {
            tracks.push(w);
        }
    }
    (tracks.clone(), wanted.map(|w| tracks.iter().position(|t| *t == w).unwrap_or(0)))
}

/// Linha do ffmpeg que decodifica `tracks` juntas, numa thread: uma faixa por
/// canal, mono 8 kHz, completada com silêncio até `secs`.
fn decode_args(inputs: &[String], tracks: &[(usize, usize)], secs: f64) -> Vec<String> {
    let mut args: Vec<String> = ["-nostdin", "-loglevel", "error", "-filter_threads", "1"].map(String::from).to_vec();
    for i in inputs {
        args.extend(["-threads".into(), "1".into(), "-i".into(), i.clone()]);
    }
    let chains: String = tracks.iter().enumerate().map(|(k, (i, t))| format!("[{i}:a:{t}]aformat=sample_fmts=s16:sample_rates={RATE}:channel_layouts=mono,apad[c{k}];")).collect();
    let labels: String = (0..tracks.len()).map(|k| format!("[c{k}]")).collect();
    let merge = if tracks.len() == 1 { "anull".to_owned() } else { format!("amerge=inputs={}", tracks.len()) };
    args.extend(["-filter_complex".into(), format!("{chains}{labels}{merge}[m]")]);
    args.extend(["-map", "[m]", "-t"].map(String::from));
    args.extend([format!("{secs:.3}"), "-f".into(), "s16le".into(), "pipe:1".into()]);
    args
}

/// Lê a saída do ffmpeg (`n` faixas intercaladas) quadro a quadro.
async fn read_energies(stdout: tokio::process::ChildStdout, n: usize) -> Result<Vec<Vec<f32>>> {
    use tokio::io::AsyncReadExt;
    let mut reader = tokio::io::BufReader::with_capacity(1 << 16, stdout);
    let mut chunk = vec![0u8; RATE / FPS * n * 2];
    let mut out = vec![Vec::new(); n];
    loop {
        match reader.read_exact(&mut chunk).await {
            Ok(_) => push_frame(&mut out, &chunk),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(out),
            Err(e) => return Err(e.into()),
        }
    }
}

// ------------------------------------------------------------ faixas de áudio

#[derive(Debug, Clone)]
pub(crate) struct Track {
    /// posição entre as faixas de áudio do arquivo (0:a:N)
    pub(crate) n: usize,
    pub(crate) lang: String,
    pub(crate) title: String,
    pub(crate) channels: u32,
}

/// Faixa de legenda (posição entre as legendas do arquivo, 0:s:N).
#[derive(Debug, Clone)]
pub(crate) struct SubTrack {
    pub(crate) n: usize,
    lang: String,
    title: String,
    codec: String,
    /// só as falas em outro idioma (incompleta)
    forced: bool,
    /// para surdos (com descrição de sons)
    sdh: bool,
}

impl SubTrack {
    fn portuguese(&self) -> bool {
        portuguese_tag(&self.lang, &self.title)
    }
    fn brazilian(&self) -> bool {
        let t = self.title.to_lowercase();
        ["pob", "ptb", "pt-br"].contains(&self.lang.as_str()) || ["brazil", "brasil", "pt-br", "(br)"].iter().any(|k| t.contains(k))
    }
}

#[derive(Debug)]
pub(crate) struct Probed {
    pub(crate) duration: f64,
    pub(crate) tracks: Vec<Track>,
    pub(crate) subs: Vec<SubTrack>,
}

/// As faixas de um tipo ("audio", "subtitle"), numeradas como o ffmpeg (0:a:N, 0:s:N).
fn streams_of<'a>(v: &'a Value, kind: &'a str) -> impl Iterator<Item = (usize, &'a Value)> + 'a {
    v["streams"].as_array().into_iter().flatten().filter(move |s| s["codec_type"] == kind).enumerate()
}

fn tag(s: &Value, key: &str) -> String {
    s["tags"][key].as_str().unwrap_or_default().to_owned()
}

fn sub_track(n: usize, s: &Value) -> SubTrack {
    let title = tag(s, "title");
    let t = title.to_lowercase();
    SubTrack {
        n,
        lang: tag(s, "language").to_lowercase(),
        codec: s["codec_name"].as_str().unwrap_or_default().to_owned(),
        forced: s["disposition"]["forced"] == 1 || t.contains("forced") || t.contains("forçad"),
        sdh: s["disposition"]["hearing_impaired"] == 1 || t.contains("sdh"),
        title,
    }
}

fn probed(v: &Value) -> Probed {
    let tracks = streams_of(v, "audio")
        .map(|(n, s)| Track { n, lang: tag(s, "language").to_lowercase(), title: tag(s, "title"), channels: s["channels"].as_u64().unwrap_or(2) as u32 })
        .collect();
    let subs = streams_of(v, "subtitle").map(|(n, s)| sub_track(n, s)).collect();
    Probed { duration: v["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0), tracks, subs }
}

/// Português pela tag de idioma ou pelo título da faixa.
fn portuguese_tag(lang: &str, title: &str) -> bool {
    let title = title.to_lowercase();
    ["por", "pt", "pob", "ptb", "pt-br"].contains(&lang) || ["portug", "brasil", "brazil", "dublad"].iter().any(|k| title.contains(k))
}

pub(crate) fn is_portuguese(t: &Track) -> bool {
    portuguese_tag(&t.lang, &t.title)
}

/// A legenda em português da dublagem que entra no arquivo final — só se o
/// vídeo não tem nenhuma em português. Só as de texto (as de imagem,
/// PGS/VobSub, não têm como reescrever os tempos); a completa e normal
/// primeiro, a SDH depois e a forçada (incompleta) por último; no mesmo tipo,
/// a PT-BR antes da PT-PT.
pub(crate) fn dub_subtitle<'a>(video: &[SubTrack], dub: &'a [SubTrack]) -> Option<&'a SubTrack> {
    if video.iter().any(SubTrack::portuguese) {
        return None;
    }
    dub.iter().filter(|s| s.portuguese() && crate::subs::TEXT_CODECS.contains(&s.codec.as_str())).min_by_key(|s| (s.forced, s.sdh, !s.brazilian(), s.n))
}

/// (faixa PT-BR da dublagem, faixa da dublagem comparada, faixa do vídeo comparada).
/// Numa dublagem "dual áudio", o original dela comparado com o do vídeo tem
/// as mesmas vozes e dá o pico mais nítido; sem ele, compara a própria dublagem.
pub(crate) fn pick_tracks(video: &[Track], dub: &[Track]) -> Result<(usize, usize, usize)> {
    let pt = match dub.iter().find(|t| is_portuguese(t)) {
        Some(t) => t.n,
        None if dub.len() == 1 => dub[0].n,
        None => bail!("a versão da dublagem não tem faixa de áudio marcada como português"),
    };
    let original = video.iter().find(|t| !is_portuguese(t)).or(video.first()).context("a versão do vídeo não tem áudio")?;
    let pair = dub.iter().filter(|d| d.n != pt && !d.lang.is_empty()).find_map(|d| video.iter().find(|v| v.lang == d.lang).map(|v| (d.n, v.n)));
    Ok(match pair {
        Some((d, v)) => (pt, d, v),
        None => (pt, pt, original.n),
    })
}

/// Layout AAC padrão para `channels` canais (e quantos ficam): até 2 como
/// vêm, mais que isso em 5.1 — o maior que os navegadores tocam.
pub(crate) fn aac_layout(channels: u32) -> (&'static str, u32) {
    match channels {
        0 | 1 => ("mono", 1),
        2 => ("stereo", 2),
        _ => ("5.1", 6),
    }
}

// ------------------------------------------------------------ ffmpeg

impl Orchestrator {
    /// ffmpeg/ffprobe com acesso aos downloads. Com `container` configurado,
    /// roda numa cópia descartável da mesma imagem com os [[paths]] montados
    /// como o Radarr os vê (o container do Jellyfin só enxerga a biblioteca);
    /// sem, o do host. `name` dá nome ao container (um reinício o derruba).
    pub(crate) async fn media_tool(&self, bin: &str, name: Option<&str>) -> Result<Command> {
        let t = &self.streamer()?.transcode;
        let Some(c) = &t.container else { return Ok(Command::new(bin)) };
        let out = Command::new("docker").args(["inspect", "-f", "{{.Config.Image}}", c]).output().await.context("docker inspect")?;
        let image = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !out.status.success() || image.is_empty() {
            bail!("container {c}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let mut cmd = Command::new("docker");
        cmd.args(["run", "--rm", "--user", &format!("{}:{}", rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw()), "--entrypoint", bin]);
        for m in &self.cfg.paths {
            cmd.args(["-v", &format!("{}:{}", m.to, m.from)]);
        }
        // o cache de dublagem (fora dos [[paths]]) entra no mesmo caminho; criado
        // aqui, com o nosso uid, para o docker não criá-lo como root
        let cache = crate::dubcache::cache_dir(&self.streamer()?.state_dir);
        std::fs::create_dir_all(&cache).with_context(|| format!("criando {}", cache.display()))?;
        cmd.args(["-v", &format!("{0}:{0}", cache.display())]);
        if let Some(n) = name {
            let _ = Command::new("docker").args(["rm", "-f", n]).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
            cmd.args(["--name", n]);
        }
        cmd.arg(image);
        Ok(cmd)
    }

    /// Caminho como o ffmpeg o enxerga.
    pub(crate) fn tool_path(&self, host: &Path) -> Result<String> {
        let streamer = self.streamer()?;
        if streamer.transcode.container.is_none() {
            return Ok(host.to_string_lossy().into_owned());
        }
        container_tool_path(&self.cfg, &crate::dubcache::cache_dir(&streamer.state_dir), host)
    }

    pub(crate) async fn probe_file(&self, file: &Path) -> Result<Probed> {
        let t = self.streamer()?.transcode.ffprobe.clone();
        let out = self
            .media_tool(&t, None)
            .await?
            .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams", &self.tool_path(file)?])
            .kill_on_drop(true)
            .output()
            .await?;
        if !out.status.success() {
            bail!("ffprobe: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(probed(&serde_json::from_slice(&out.stdout)?))
    }

    /// As faixas da sincronia — a do vídeo (`vtrack`), a comparada da
    /// dublagem (`dtrack`) e a PT dela (`pt`) — decodificadas UMA vez, num só
    /// ffmpeg (`-threads 1`) em mono 8 kHz; só a energia a cada 10 ms fica na
    /// memória (~4 bytes por faixa a cada 10 ms).
    pub(crate) async fn sync_energies(&self, video: &Path, vtrack: usize, dub: &Path, dtrack: usize, pt: usize, secs: f64) -> Result<Energies> {
        let t = self.streamer()?.transcode.ffmpeg.clone();
        let same = video == dub;
        let (tracks, roles) = decode_plan(same, vtrack, dtrack, pt);
        let inputs: Vec<String> = if same { vec![self.tool_path(video)?] } else { vec![self.tool_path(video)?, self.tool_path(dub)?] };
        let args = decode_args(&inputs, &tracks, secs);
        let mut child = self.media_tool(&t, None).await?.args(&args).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()?;
        let stdout = child.stdout.take().context("ffmpeg sem saída")?;
        let mut energies = tokio::time::timeout(Duration::from_secs(900), read_energies(stdout, tracks.len())).await.context("a leitura do áudio demorou demais")??;
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            bail!("ffmpeg: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let mut take = |role: usize| std::mem::take(&mut energies[roles[role]]);
        let (video, dub) = (take(0), take(1));
        // a PT pode ser a própria faixa comparada (já tirada)
        let pt = if roles[2] == roles[1] { dub.clone() } else { take(2) };
        Ok(Energies { video, dub, pt })
    }

    /// Atraso (e velocidade) da dublagem em relação ao vídeo; com cortes
    /// diferentes, os trechos (detector de saltos). `pt`: a faixa PT da
    /// dublagem, onde se escolhe o ponto de corte.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn check_sync(&self, video: &Path, v: &Probed, vtrack: usize, dub: &Path, d: &Probed, dtrack: usize, pt: usize) -> Result<SyncReport> {
        if v.duration < 600.0 || d.duration < 600.0 {
            bail!("vídeo curto demais para conferir a sincronia");
        }
        let t0 = std::time::Instant::now();
        let e = self.sync_energies(video, vtrack, dub, dtrack, pt, v.duration.max(d.duration) + 1.0).await?;
        let decoded = t0.elapsed().as_secs_f64();
        let (vdur, ddur) = (v.duration, d.duration);
        let report = tokio::task::spawn_blocking(move || sync_report(&e, vdur, ddur)).await?;
        info!("sincronia: áudio decodificado em {decoded:.1} s, conferido em {:.2} s", t0.elapsed().as_secs_f64() - decoded);
        report
    }

    /// Junta o vídeo com a dublagem (primeira faixa, a padrão) e os áudios e
    /// legendas originais. A dublagem é recodificada (AAC): cortar o atraso e
    /// ajustar a velocidade com precisão pede filtro, e copiar um áudio
    /// "cortado" dependeria de onde caem os pacotes. Sem legenda em português
    /// no vídeo, a da dublagem entra junto, com os tempos acertados pelo mesmo
    /// atraso e velocidade (`dub_subtitle`, `retimed_subtitle`); se ela falhar,
    /// junta sem.
    pub(crate) async fn join(&self, label: &str, video: (&Path, &Probed), dub: (&Path, &Probed), pt: &Track, sync: &SyncReport) -> Result<PathBuf> {
        let ((video, v), (dub, d)) = (video, dub);
        let stream_cfg = self.cfg.stream.as_ref().context("configure [stream]")?;
        let name = format!("{} (brazilian)", folder_name(video.file_stem().and_then(|s| s.to_str()).unwrap_or("filme")));
        let dir = stream_cfg.download_dir.join(&name);
        std::fs::create_dir_all(&dir).with_context(|| format!("criando {}", dir.display()))?;
        let out = dir.join(format!("{name}.mkv"));

        let sub = match dub_subtitle(&v.subs, &d.subs) {
            Some(s) => self.retimed_subtitle(dub, s, sync, &dir).await.inspect_err(|e| warn!("{label}: legenda PT da dublagem ficou de fora: {e:#}")).ok(),
            None => None,
        };
        let files = JoinFiles {
            video: self.tool_path(video)?,
            dub: self.tool_path(dub)?,
            sub: sub.as_deref().map(|f| self.tool_path(f)).transpose()?,
            out: self.tool_path(&out)?,
            mp4: video.extension().and_then(|e| e.to_str()).is_some_and(|e| ["mp4", "m4v", "mov"].contains(&e.to_lowercase().as_str())),
        };
        let args = join_args(&files, pt, sync, v.subs.len());

        let t = self.streamer()?.transcode.ffmpeg.clone();
        let res = self.media_tool(&t, Some(&format!("anubis-juntar-{label}"))).await?.args(&args).kill_on_drop(true).output().await?;
        if !res.status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            bail!("ffmpeg: {}", String::from_utf8_lossy(&res.stderr).trim());
        }
        if let Some(f) = sub {
            let _ = std::fs::remove_file(f);
            info!("{label}: legenda PT da dublagem embutida junto");
        }
        Ok(out)
    }

    /// A legenda `sub` da dublagem em WebVTT, com os tempos já no referencial
    /// do vídeo: t_vídeo = (t_dublagem − offset) ÷ speed no trecho em que cai,
    /// os mesmos cortes e velocidade que o filtro do `join` aplica ao áudio. Gravada em `dir`
    /// (a pasta do arquivo juntado, que o ffmpeg do container enxerga).
    async fn retimed_subtitle(&self, dub: &Path, sub: &SubTrack, sync: &SyncReport, dir: &Path) -> Result<PathBuf> {
        let t = self.streamer()?.transcode.ffmpeg.clone();
        let args = subtitle_args(&self.tool_path(dub)?, sub.n);
        let out = tokio::time::timeout(Duration::from_secs(300), self.media_tool(&t, None).await?.args(&args).kill_on_drop(true).output())
            .await
            .context("a leitura da legenda demorou demais")??;
        if !out.status.success() {
            bail!("ffmpeg (legenda): {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        // os mesmos trechos do áudio (um só: (t − offset) ÷ speed, como antes)
        let vtt = crate::subs::retime_vtt_with(&String::from_utf8_lossy(&out.stdout), &|t| crate::syncscan::dub_to_video(t, &sync.segments, sync.speed));
        if !vtt.contains("-->") {
            bail!("nenhuma fala sobrou depois de acertar os tempos");
        }
        let file = dir.join("legenda-pt.vtt");
        std::fs::write(&file, vtt).with_context(|| format!("gravando {}", file.display()))?;
        Ok(file)
    }
}

/// Caminhos (como o ffmpeg os vê) de uma junção.
struct JoinFiles {
    video: String,
    dub: String,
    /// legenda PT da dublagem, já com os tempos do vídeo
    sub: Option<String>,
    out: String,
    mp4: bool,
}

/// Filtro da dublagem: corta o atraso (ou acrescenta silêncio), acerta a
/// velocidade e fixa o layout de canais. Com vários trechos, `pieces_chain`.
fn dub_chain(pt: &Track, sync: &SyncReport) -> String {
    if sync.segments.len() > 1 {
        return format!("{},aformat=channel_layouts={}", pieces_chain(sync), aac_layout(pt.channels).0);
    }
    let mut chain = if sync.offset >= 0.0 {
        format!("atrim=start={:.3},asetpts=PTS-STARTPTS", sync.offset)
    } else {
        format!("adelay=delays={}:all=1", (-sync.offset * 1000.0).round())
    };
    if (sync.speed - 1.0).abs() > 1e-9 {
        // atempo = velocidade de reprodução (duração ÷ speed); mantém o tom
        chain.push_str(&format!(",atempo={:.9}", sync.speed));
    }
    // layout padrão: sem ele (dublagem com layout "unknown") o AAC grava os
    // canais num PCE, que os navegadores recusam ("não tocou no navegador")
    chain.push_str(&format!(",aformat=channel_layouts={}", aac_layout(pt.channels).0));
    chain
}

/// duração das rampas de volume nas emendas entre trechos (s)
const SEAM_FADE: f64 = 0.03;

/// Filtro por trechos: velocidade primeiro (`atempo`), depois um `atrim`
/// por trecho (`syncscan::pieces`, tempo já na velocidade do vídeo), rampas
/// de 30 ms nas emendas, silêncio (`adelay`) onde o vídeo tem cena a mais ou
/// a dublagem começa adiantada, e `concat`. Termina num rótulo implícito
/// (o chamador põe `[dub]`).
fn pieces_chain(sync: &SyncReport) -> String {
    let pieces = crate::syncscan::pieces(&sync.segments, sync.speed);
    let n = pieces.len();
    let tempo = if (sync.speed - 1.0).abs() > 1e-9 { format!("atempo={:.9},", sync.speed) } else { String::new() };
    let split: String = (0..n).map(|i| format!("[p{i}]")).collect();
    let parts: String = pieces.iter().enumerate().map(|(i, p)| format!(";[p{i}]{}[q{i}]", piece_chain(*p, i > 0))).collect();
    let joined: String = (0..n).map(|i| format!("[q{i}]")).collect();
    format!("{tempo}asplit={n}{split}{parts};{joined}concat=n={n}:v=0:a=1")
}

/// Um trecho: (silêncio antes, início, fim) da dublagem; `fade_in` quando
/// há uma emenda antes.
fn piece_chain((silence, start, end): (f64, f64, Option<f64>), fade_in: bool) -> String {
    let mut chain = match end {
        Some(e) => format!("atrim=start={start:.3}:end={e:.3},asetpts=PTS-STARTPTS"),
        None => format!("atrim=start={start:.3},asetpts=PTS-STARTPTS"),
    };
    if fade_in {
        chain.push_str(&format!(",afade=t=in:d={SEAM_FADE}"));
    }
    if let Some(e) = end {
        chain.push_str(&format!(",afade=t=out:st={:.3}:d={SEAM_FADE}", (e - start - SEAM_FADE).max(0.0)));
    }
    if silence > 0.0 {
        chain.push_str(&format!(",adelay=delays={}:all=1", (silence * 1000.0).round()));
    }
    chain
}

/// Argumentos do ffmpeg para extrair a legenda `n` em WebVTT na saída padrão.
fn subtitle_args(input: &str, n: usize) -> Vec<String> {
    ["-nostdin", "-loglevel", "error", "-i", input, "-map", &format!("0:s:{n}"), "-f", "webvtt", "pipe:1"].map(String::from).to_vec()
}

/// Metadados da legenda PT acrescentada (a `k`-ésima legenda da saída, depois
/// das do vídeo): em SRT, idioma e título, sem ser a padrão — o áudio padrão
/// já é a dublagem.
fn added_sub_args(k: usize) -> Vec<String> {
    let s = format!("s:s:{k}");
    vec![format!("-c:s:{k}"), "srt".into(), format!("-metadata:{s}"), "language=por".into(), format!("-metadata:{s}"), "title=Português (BR)".into(), format!("-disposition:s:{k}"), "0".into()]
}

/// A linha do ffmpeg do `join`. `video_subs`: quantas legendas o vídeo tem
/// (a da dublagem entra depois delas).
fn join_args(f: &JoinFiles, pt: &Track, sync: &SyncReport, video_subs: usize) -> Vec<String> {
    let (_, channels) = aac_layout(pt.channels);
    // legendas numa terceira leitura do vídeo: vindas da mesma do vídeo, as
    // esparsas (minutos sem pacote) fazem o ffmpeg ler o vídeo adiante da
    // dublagem, e ela acaba gravada longe da cena (Loki S02E05: os últimos
    // 10 min no fim do arquivo; o player, que pula até a cena, quebra)
    let mut args: Vec<String> = ["-nostdin", "-y", "-loglevel", "error"].map(String::from).to_vec();
    for input in [&f.video, &f.dub, &f.video].into_iter().chain(f.sub.as_ref()) {
        args.extend(["-i".into(), input.clone()]);
    }
    args.extend(["-filter_complex".into(), format!("[1:a:{}]{}[dub]", pt.n, dub_chain(pt, sync))]);
    args.extend(["-map", "0:v:0", "-map", "[dub]", "-map", "0:a", "-map", "2:s?"].map(String::from));
    if f.sub.is_some() {
        args.extend(["-map", "3:0"].map(String::from));
    }
    args.extend(["-map", "2:t?", "-map_metadata", "0", "-map_chapters", "0"].map(String::from));
    // tudo copiado, menos a dublagem; legendas de MP4 (mov_text) não entram em MKV
    args.extend(["-c", "copy", "-c:a:0", "aac"].map(String::from));
    args.extend(["-b:a:0".into(), format!("{}k", (channels * 64).max(128))]);
    if f.mp4 {
        args.extend(["-c:s", "srt"].map(String::from));
    }
    if f.sub.is_some() {
        args.extend(added_sub_args(video_subs));
    }
    args.extend(["-metadata:s:a:0", "language=por", "-metadata:s:a:0", "title=Português (BR)", "-disposition:a", "0", "-disposition:a:0", "default"].map(String::from));
    args.push(f.out.clone());
    args
}

// ------------------------------------------------------------ pedido

impl Orchestrator {
    /// Dublagem automática: baixa só a dublagem `dub` e a embute no arquivo
    /// da biblioteca. Segue sozinho até o Radarr/Sonarr; o job diz como acabou.
    pub async fn start_dub(self: &Arc<Self>, target: Target, title: String, library: LibraryVideo, dub: &Candidate) -> Result<Arc<MuxJob>> {
        let key = target.key();
        let old = self.muxes.lock().await.get(&key).cloned();
        if old.as_ref().is_some_and(|j| j.active()) {
            bail!("já recebendo dublagem");
        }
        let stream_cfg = self.cfg.stream.as_ref().context("configure [stream]")?;
        let base = stream_cfg.download_dir.join(format!(".juntar-{}", target.label()));
        // sem ninguém esperando: a dublagem tem mais tempo para achar quem a tenha
        let (audio, ah) = self.mux_source(dub, &base, target.episode(), Duration::from_secs(10 * 60)).await?;
        if let Some(old) = old {
            self.discard_sources(&old, &[audio.info_hash.clone()].into()).await;
        }
        info!("dublagem automática: {title} — {}", dub.title);
        let job = MuxJob::new(MuxInfo { target, title, video: None, library: Some(library), audio, step: Step::Downloading, error: None }, vec![ah]);
        self.muxes.lock().await.insert(key, job.clone());
        self.save_muxes().await;
        tokio::spawn(run(self.clone(), job.clone()));
        Ok(job)
    }

    async fn mux_source(&self, c: &Candidate, base: &Path, episode: Option<(i64, i64)>, wait: Duration) -> Result<(Source, Arc<ManagedTorrent>)> {
        let streamer = self.streamer()?;
        let source = self.fetch_source(&c.raw).await?;
        let folder = base.join(folder_name(&c.title));
        let h = self.add_torrent(&source, &folder, wait).await?;
        let (file_id, _, rel) = h.with_metadata(|m| video_file(&m.file_infos, episode))?.context("o torrent não tem o vídeo")?;
        let only_file = h.with_metadata(|m| m.file_infos.len())? > 1;
        if only_file {
            streamer.api.api_torrent_action_update_only_files(TorrentIdOrHash::Id(h.id()), &HashSet::from([file_id])).await?;
        }
        let info_hash = h.info_hash().as_string();
        let (magnet, torrent_file) = match &source {
            TorrentSource::Magnet(m) => (Some(m.clone()), None),
            TorrentSource::File(b) => {
                let f = streamer.state_dir.join("torrents").join(format!("{info_hash}.torrent"));
                std::fs::write(&f, b)?;
                (None, Some(f))
            }
        };
        let host_file = folder.join(&rel);
        Ok((Source { title: c.title.clone(), info_hash, magnet, torrent_file, folder, file_id, only_file, host_file }, h))
    }

    /// Estado para a página.
    pub async fn mux_status(&self, kind: Kind, id: i64) -> Option<Value> {
        let job = self.muxes.lock().await.get(&(kind, id)).cloned()?;
        let info = job.info();
        let handles = job.handles.lock().unwrap().clone();
        let progress = |hash: &str| {
            handles.iter().find(|h| h.info_hash().as_string() == hash).map_or(1.0, |h| {
                let s = h.stats();
                if s.total_bytes > 0 { s.progress_bytes as f64 / s.total_bytes as f64 } else { 0.0 }
            })
        };
        let jellyfin_url = if info.step == Step::Done && kind == Kind::Movie { self.status(kind, id).await.ok().and_then(|s| s.jellyfin_url) } else { None };
        let video = match &info.video {
            Some(v) => json!({ "title": v.title, "progress": progress(&v.info_hash) }),
            None => json!({ "title": "o arquivo da biblioteca", "progress": 1.0 }),
        };
        Some(json!({
            "title": info.title,
            "auto": info.library.is_some(),
            "step": info.step,
            "error": info.error,
            "video": video,
            "audio": { "title": info.audio.title, "progress": progress(&info.audio.info_hash) },
            "sync": *job.sync.lock().unwrap(),
            "jellyfin_url": jellyfin_url,
        }))
    }

    /// Desiste (ou limpa uma tentativa que falhou): apaga os downloads.
    pub async fn cancel_mux(&self, kind: Kind, id: i64) -> Result<()> {
        let job = self.muxes.lock().await.remove(&(kind, id)).context("nada sendo juntado aqui")?;
        if matches!(job.info().step, Step::Joining | Step::Importing) {
            self.muxes.lock().await.insert((kind, id), job);
            bail!("já está juntando — espere terminar");
        }
        self.discard_sources(&job, &HashSet::new()).await;
        self.save_muxes().await;
        Ok(())
    }

    /// Tira os torrents do librqbit e apaga os arquivos (menos `keep`).
    async fn discard_sources(&self, job: &MuxJob, keep: &HashSet<String>) {
        let Ok(streamer) = self.streamer() else { return };
        let info = job.info();
        let handles: Vec<Arc<ManagedTorrent>> = std::mem::take(&mut *job.handles.lock().unwrap());
        for h in handles.iter().filter(|h| !keep.contains(&h.info_hash().as_string())) {
            if let Err(e) = streamer.api.session().delete(TorrentIdOrHash::Id(h.id()), true).await {
                warn!("{}: não tirei o torrent do librqbit: {e:#}", info.title);
            }
        }
        for s in job.sources().iter().filter(|s| !keep.contains(&s.info_hash)) {
            let _ = std::fs::remove_dir_all(&s.folder);
            if let Some(f) = &s.torrent_file {
                let _ = std::fs::remove_file(f);
            }
        }
        // a pasta .juntar-N fica vazia quando nada foi reaproveitado
        if let Some(base) = info.audio.folder.parent() {
            let _ = std::fs::remove_dir(base);
        }
    }

    async fn save_muxes(&self) {
        let Ok(streamer) = self.streamer() else { return };
        let list: Vec<MuxInfo> = self.muxes.lock().await.values().map(|j| j.info()).filter(|i| i.step != Step::Done).collect();
        let path = streamer.state_dir.join(JOBS_FILE);
        crate::disk::save_json_or_warn(&path, &list).await;
    }

    /// Retoma o que estava sendo juntado antes de um reinício.
    pub async fn restore_muxes(self: &Arc<Self>) -> Result<()> {
        let streamer = self.streamer()?;
        let path = streamer.state_dir.join(JOBS_FILE);
        let Ok(bytes) = std::fs::read(&path) else { return Ok(()) };
        let saved: Vec<MuxInfo> = serde_json::from_slice(&bytes).with_context(|| format!("lendo {}", path.display()))?;
        for info in saved {
            let mut handles = vec![];
            for s in info.video.iter().chain([&info.audio]) {
                match streamer.find_handle(&s.info_hash) {
                    Some(h) => handles.push(h),
                    None if info.step != Step::Failed => match self.readd(s).await {
                        Ok(h) => handles.push(h),
                        Err(e) => warn!("{}: não deu para retomar {}: {e:#}", info.title, s.title),
                    },
                    None => {}
                }
            }
            let (key, step) = (info.target.key(), info.step);
            let job = MuxJob::new(info, handles);
            self.muxes.lock().await.insert(key, job.clone());
            if step != Step::Failed {
                tokio::spawn(run(self.clone(), job));
            }
        }
        Ok(())
    }

    async fn readd(&self, s: &Source) -> Result<Arc<ManagedTorrent>> {
        let source = match (&s.magnet, &s.torrent_file) {
            (Some(m), _) => TorrentSource::Magnet(m.clone()),
            (None, Some(f)) => TorrentSource::File(std::fs::read(f)?.into()),
            _ => bail!("sem magnet nem .torrent gravado"),
        };
        let h = self.add_torrent(&source, &s.folder, crate::stream::ADD_TIMEOUT).await?;
        if s.only_file {
            self.streamer()?.api.api_torrent_action_update_only_files(TorrentIdOrHash::Id(h.id()), &HashSet::from([s.file_id])).await?;
        }
        Ok(h)
    }

    async fn run_mux(&self, job: &MuxJob) -> Result<()> {
        let info = job.info();
        let handles = job.handles.lock().unwrap().clone();
        if handles.len() < job.sources().len() {
            bail!("um dos downloads se perdeu — comece de novo");
        }
        job.set(Step::Downloading, None);
        for h in &handles {
            wait_or_stall(h).await?;
        }

        job.set(Step::Checking, None);
        self.save_muxes().await;
        let video = match (&info.library, &info.video) {
            (Some(l), _) => &l.file,
            (None, Some(v)) => &v.host_file,
            (None, None) => bail!("sem vídeo"),
        };
        let dub = &info.audio.host_file;
        let (v, d) = (self.probe_file(video).await?, self.probe_file(dub).await?);
        let (pt, dtrack, vtrack) = pick_tracks(&v.tracks, &d.tracks)?;
        let sync = self.check_sync(video, &v, vtrack, dub, &d, dtrack, pt).await?;
        info!("{}: dublagem {}, velocidade {:.5}", info.title, describe_segments(&sync.segments), sync.speed);
        *job.sync.lock().unwrap() = Some(sync.clone());

        job.set(Step::Joining, None);
        let pt = d.tracks.iter().find(|t| t.n == pt).cloned().context("faixa da dublagem sumiu")?;
        let out = self.join(&info.target.label(), (video, &v), (dub, &d), &pt, &sync).await?;
        // faixa PT-BR já sincronizada: guarda pra reaproveitar se o vídeo
        // trocar de novo depois (upgrade de qualidade do Sonarr/Radarr),
        // sem precisar buscar e baixar dublagem de novo nos indexadores
        let (kind, id) = info.target.key();
        self.cache_dub(&crate::autodub::key(kind, id), &out, &pt, &info.title).await;

        job.set(Step::Importing, None);
        let old_file_id = info.library.as_ref().map(|l| l.file_id);
        let imported = match info.target {
            Target::Movie { .. } => self.import_joined(info.target, &info.title, old_file_id, &out).await,
            Target::Episode { .. } => self.import_episode(info.target, &info.title, old_file_id, &out).await,
        };
        if let Some(dir) = out.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
        imported?;
        if let Some(inode) = info.library.as_ref().and_then(|l| l.inode)
            && let Err(e) = self.drop_replaced_torrent(inode).await
        {
            warn!("{}: torrent da versão sem dublagem não removido: {e:#}", info.title);
        }
        self.discard_sources(job, &HashSet::new()).await;
        job.set(Step::Done, None);
        self.save_muxes().await;
        info!("{}: dublagem juntada e na biblioteca", info.title);
        Ok(())
    }

    /// Import manual no Radarr: o idioma vai marcado (PT-BR + o original), sem
    /// depender do nome do arquivo. `old_file_id`: o arquivo trocado (filme já
    /// na biblioteca), pra saber quando o Radarr terminou de importar.
    pub(crate) async fn import_joined(&self, target: Target, title: &str, old_file_id: Option<i64>, out: &Path) -> Result<()> {
        let Target::Movie { movie_id, .. } = target else { bail!("não é filme") };
        let radarr = self.radarr.as_ref().context("Radarr não configurado")?;
        let folder = self.cfg.container_path(out.parent().context("arquivo sem pasta")?).context("a pasta de download está fora dos [[paths]]")?;
        // só a pasta: com movieId o Radarr lista a pasta do filme na biblioteca
        let items = radarr.get_json(&format!("manualimport?folder={}&filterExistingFiles=false", url_encode(&folder))).await?;
        let name = out.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let item = items
            .as_array()
            .and_then(|a| a.iter().find(|i| i["path"].as_str().is_some_and(|p| p.ends_with(name))))
            .context("o Radarr não viu o arquivo juntado")?;
        if let Some(r) = item["rejections"].as_array().filter(|r| !r.is_empty()) {
            warn!("{title}: o Radarr apontou {r:?} (import manual segue mesmo assim)");
        }
        let mut languages = vec![json!({ "id": RADARR_PT_BR, "name": "Portuguese (Brazil)" })];
        languages.extend(
            item["languages"].as_array().into_iter().flatten().filter(|l| l["id"].as_i64().is_some_and(|id| id > 0) && !l["name"].as_str().unwrap_or_default().starts_with("Portuguese")).cloned(),
        );
        let file = json!({
            "path": item["path"],
            "movieId": movie_id,
            "quality": item["quality"],
            "languages": languages,
            "releaseGroup": item["releaseGroup"],
            "indexerFlags": 0,
        });
        radarr.send_json(Method::POST, "command", &json!({ "name": "ManualImport", "files": [file], "importMode": "move" })).await?;
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let now = radarr.movie(movie_id).await?["movieFile"]["id"].as_i64();
            if !out.exists() && now.is_some() && now != old_file_id {
                return radarr.set_movie_monitored(movie_id, true).await;
            }
        }
        bail!("o Radarr não importou em 10 min (veja System → Events no Radarr)")
    }

    /// O mesmo no Sonarr, dizendo de que série e episódio é.
    pub(crate) async fn import_episode(&self, target: Target, title: &str, old_file_id: Option<i64>, out: &Path) -> Result<()> {
        let Target::Episode { episode_id, series_id, .. } = target else { bail!("não é episódio") };
        let sonarr = self.sonarr.as_ref().context("Sonarr não configurado")?;
        let folder = self.cfg.container_path(out.parent().context("arquivo sem pasta")?).context("a pasta de download está fora dos [[paths]]")?;
        let items = sonarr.get_json(&format!("manualimport?folder={}&filterExistingFiles=false", url_encode(&folder))).await?;
        let name = out.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let item = items
            .as_array()
            .and_then(|a| a.iter().find(|i| i["path"].as_str().is_some_and(|p| p.ends_with(name))))
            .context("o Sonarr não viu o arquivo juntado")?;
        let _ = title;
        let mut languages = vec![json!({ "id": SONARR_PT_BR, "name": "Portuguese (Brazil)" })];
        languages.extend(
            item["languages"].as_array().into_iter().flatten().filter(|l| l["id"].as_i64().is_some_and(|id| id > 0) && !l["name"].as_str().unwrap_or_default().starts_with("Portuguese")).cloned(),
        );
        let file = json!({
            "path": item["path"],
            "seriesId": series_id,
            "episodeIds": [episode_id],
            "quality": item["quality"],
            "releaseType": "singleEpisode",
            "languages": languages,
            "releaseGroup": item["releaseGroup"],
            "indexerFlags": 0,
        });
        sonarr.send_json(Method::POST, "command", &json!({ "name": "ManualImport", "files": [file], "importMode": "move" })).await?;
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let now = sonarr.episode(episode_id).await?["episodeFileId"].as_i64().filter(|id| *id > 0);
            if !out.exists() && now.is_some() && now != old_file_id {
                return sonarr.monitor_episodes(&[episode_id]).await;
            }
        }
        bail!("o Sonarr não importou em 10 min (veja System → Events no Sonarr)")
    }
}

/// Espera o download terminar; parado por `STALL`, desiste.
async fn wait_or_stall(h: &Arc<ManagedTorrent>) -> Result<()> {
    let (mut seen, mut since) = (h.stats().progress_bytes, std::time::Instant::now());
    let done = h.wait_until_completed();
    tokio::pin!(done);
    loop {
        tokio::select! {
            r = &mut done => return r,
            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                let now = h.stats().progress_bytes;
                if now != seen {
                    (seen, since) = (now, std::time::Instant::now());
                } else if since.elapsed() >= STALL {
                    bail!("o download ficou {} min parado: ninguém compartilhando", STALL.as_secs() / 60);
                }
            }
        }
    }
}

async fn run(orch: Arc<Orchestrator>, job: Arc<MuxJob>) {
    if let Err(e) = orch.run_mux(&job).await {
        let title = job.info().title;
        warn!("{title}: juntar dublagem: {e:#}");
        job.set(Step::Failed, Some(format!("{e:#}")));
        orch.save_muxes().await;
    }
}

/// Caminho no container do ffmpeg (`media_tool`): o cache de dublagem é
/// montado no mesmo caminho do host; o resto, pelos [[paths]].
fn container_tool_path(cfg: &crate::config::Config, cache: &Path, host: &Path) -> Result<String> {
    if host.starts_with(cache) {
        return Ok(host.to_string_lossy().into_owned());
    }
    cfg.container_path(host).with_context(|| format!("{} está fora dos [[paths]]", host.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_container_sees_dub_cache_and_paths() {
        let cfg: crate::config::Config = toml::from_str(
            r#"
            [server]
            listen = "127.0.0.1:0"
            [storage]
            path = "/"
            start_percent = 85.0
            stop_percent = 75.0
            min_age_days = 7
            interval_minutes = 30
            dry_run = true
            [qbittorrent]
            url = "http://x"
            username = "admin"
            password_file = "/dev/null"
            [jellyfin]
            url = "http://x"
            api_key = "k"
            media_path = "/media"
            host_media_path = "/mnt/raid0/anubis/media"
            [[paths]]
            from = "/data"
            to = "/mnt/raid0/anubis"
        "#,
        )
        .unwrap();
        let cache = Path::new("/var/lib/anubis/dublagens");
        let tool = |p: &str| container_tool_path(&cfg, cache, Path::new(p));
        // dentro do cache: o mesmo caminho (montado igual no container)
        assert_eq!(tool("/var/lib/anubis/dublagens/episode_2843.m4a").unwrap(), "/var/lib/anubis/dublagens/episode_2843.m4a");
        // dentro dos [[paths]]: traduzido
        assert_eq!(tool("/mnt/raid0/anubis/media/a.mkv").unwrap(), "/data/media/a.mkv");
        // fora dos dois (inclusive um vizinho do cache com o mesmo prefixo): erro
        assert!(tool("/var/lib/anubis/pedidos.json").unwrap_err().to_string().contains("fora dos [[paths]]"));
        assert!(tool("/var/lib/anubis/dublagens2/x.m4a").is_err());
    }

    fn pcm(path: &str) -> Vec<i16> {
        std::fs::read(path).unwrap().chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
    }

    // áudio real (trechos do mesmo filme): ANUBIS_PCM=pasta cargo test -- --ignored
    #[test]
    #[ignore]
    fn locates_real_audio() {
        let dir = std::env::var("ANUBIS_PCM").unwrap();
        let reference = envelope(&pcm(&format!("{dir}/en_ref.raw")), 8000);
        for (name, secs) in [("pt_same", 60.0), ("en_shift", 67.3), ("pt_shift", 67.3), ("pt_other3000", -1.0), ("pt_other600", -1.0)] {
            let (lag, z) = locate(&reference, &envelope(&pcm(&format!("{dir}/{name}.raw")), 8000)).unwrap();
            eprintln!("{name}: {:.2} s (esperado {secs}), nitidez {z:.1}", lag as f32 / FPS as f32);
        }
    }

    // No FeuVault (docker e /data de verdade), com uma "dublagem" de resposta
    // conhecida feita com ffmpeg a partir de um filme DUAL da biblioteca
    // (ex.: adelay de 7,5 s → EXPECT="7.5,1"; atempo 25/23,976 → velocidade
    // 0.959040959; trecho removido no meio → EXPECT=falha). O binário de
    // teste (cargo test --no-run) roda lá com:
    // ANUBIS_CONFIG=… VIDEO=… DUB=… EXPECT=… binário --ignored joins_known_files
    #[tokio::test(flavor = "current_thread")]
    #[ignore]
    async fn joins_known_files() {
        let env = |k: &str| std::env::var(k).unwrap();
        let mut cfg = crate::config::Config::load(Path::new(&env("ANUBIS_CONFIG"))).unwrap();
        let s = cfg.stream.as_mut().unwrap();
        let state = std::env::temp_dir().join("anubis-teste-juntar");
        let streamer = crate::stream::Streamer::new(state, std::mem::take(&mut s.transcode), String::new()).await.unwrap();
        let orch = Orchestrator::new(cfg, Some(Arc::new(streamer))).unwrap();
        let (video, dub) = (PathBuf::from(env("VIDEO")), PathBuf::from(env("DUB")));
        let (v, d) = (orch.probe_file(&video).await.unwrap(), orch.probe_file(&dub).await.unwrap());
        let (pt, dtrack, vtrack) = pick_tracks(&v.tracks, &d.tracks).unwrap();
        eprintln!("faixas: dublagem {pt}, comparadas {dtrack} × {vtrack}");
        let t0 = std::time::Instant::now();
        let sync = orch.check_sync(&video, &v, vtrack, &dub, &d, dtrack, pt).await;
        eprintln!("conferência em {:.0} s: {sync:?}", t0.elapsed().as_secs_f64());
        let expect = env("EXPECT");
        if expect == "falha" {
            assert!(sync.is_err());
            return;
        }
        let sync = sync.unwrap();
        let (offset, speed) = expect.split_once(',').unwrap();
        assert!((sync.offset - offset.parse::<f64>().unwrap()).abs() < 0.05, "atraso {}", sync.offset);
        assert!((sync.speed - speed.parse::<f64>().unwrap()).abs() < 1e-4, "velocidade {}", sync.speed);

        let track = d.tracks.iter().find(|t| t.n == pt).unwrap().clone();
        let t0 = std::time::Instant::now();
        let out = orch.join("teste", (&video, &v), (&dub, &d), &track, &sync).await.unwrap();
        eprintln!("juntado em {:.0} s: {}", t0.elapsed().as_secs_f64(), out.display());
        // a dublagem juntada contra a faixa PT-BR original do vídeo (mesmo som): atraso zero
        let o = orch.probe_file(&out).await.unwrap();
        eprintln!("faixas do resultado: {:?}", o.tracks);
        assert_eq!(o.tracks.len(), v.tracks.len() + 1);
        let vpt = v.tracks.iter().find(|t| is_portuguese(t)).unwrap().n;
        let e = orch.sync_energies(&video, vpt, &out, 0, 0, v.duration).await.unwrap();
        for (at, p) in fast_probes(&onsets(&e.video), &onsets(&e.dub), v.duration) {
            eprintln!("resultado em {:.0} min: {:+.3} s (nitidez {:.0})", at / 60.0, p.offset, p.sharpness);
            assert!(p.offset.abs() <= 0.05 && p.sharpness >= MIN_SHARPNESS);
        }
        // opcional: entrega a um filme de teste do Radarr (apague depois)
        if let Ok(id) = std::env::var("IMPORT_MOVIE_ID") {
            let movie_id: i64 = id.parse().unwrap();
            orch.import_joined(Target::Movie { tmdb: 0, movie_id }, "teste", None, &out).await.unwrap();
            let file = &orch.radarr.as_ref().unwrap().movie(id.parse().unwrap()).await.unwrap()["movieFile"];
            eprintln!("importado: {} · idiomas {}", file["path"], file["languages"]);
        }
    }

    #[test]
    fn locates_a_shifted_signal() {
        // ruído com volume sorteado a cada 10 ms (os "ataques"); o trecho
        // começa 3,5 s dentro
        let mut x: u32 = 7;
        let mut next = || {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            x >> 16
        };
        let mut pcm = Vec::with_capacity(RATE * 30);
        for _ in 0..30 * FPS {
            let shift = next() % 10;
            pcm.extend((0..RATE / FPS).map(|_| (next() as u16 as i16) >> shift));
        }
        let probe = &pcm[RATE * 7 / 2..RATE * 7 / 2 + RATE * 10];
        let (lag, z) = locate(&envelope(&pcm, RATE), &envelope(probe, RATE)).unwrap();
        assert_eq!(lag, 350);
        assert!(z > MIN_SHARPNESS);
    }

    #[test]
    fn tries_same_speed_first_then_close_frame_rate_changes() {
        assert_eq!(speeds(1.0).first(), Some(&1.0));
        // 23,976 → 25 quadros/s (dublagem mais curta); 24 → 25 logo depois
        let s = speeds(0.9591);
        assert_eq!(s.len(), 3);
        assert!((s[1] - 24000.0 / 1001.0 / 25.0).abs() < 1e-9);
        assert!((s[2] - 24.0 / 25.0).abs() < 1e-9);
        assert_eq!(speeds(0.8), vec![1.0]);
    }

    #[test]
    fn needs_two_sharp_points_that_agree() {
        let p = |offset, sharpness| Point { minute: 0.0, offset, sharpness };
        assert_eq!(agree(&[p(1.20, 30.0), p(1.25, 28.0), p(9.0, 4.0)]), Some(1.25));
        // um corte entre os pontos: dois confiáveis discordando
        assert_eq!(agree(&[p(1.2, 30.0), p(1.2, 28.0), p(5.0, 25.0)]), None);
        assert_eq!(agree(&[p(1.2, 30.0), p(3.0, 4.0), p(9.0, 3.0)]), None);
    }

    #[test]
    fn standard_aac_layouts() {
        assert_eq!(aac_layout(2), ("stereo", 2));
        assert_eq!(aac_layout(6), ("5.1", 6));
        // 7.1 desce para 5.1; 4.0 sobe (o AAC de 4 canais também iria num PCE)
        assert_eq!(aac_layout(8), ("5.1", 6));
        assert_eq!(aac_layout(4), ("5.1", 6));
    }

    fn sub(n: usize, lang: &str, title: &str, codec: &str, forced: bool, sdh: bool) -> SubTrack {
        SubTrack { n, lang: lang.into(), title: title.into(), codec: codec.into(), forced, sdh }
    }

    #[test]
    fn picks_the_full_brazilian_text_subtitle_of_the_dub() {
        let video = [sub(0, "eng", "", "subrip", false, false)];
        let dub = [
            sub(0, "por", "", "hdmv_pgs_subtitle", false, false),
            sub(1, "por", "Forced", "subrip", true, false),
            sub(2, "por", "Portuguese (Brazil) [SDH]", "subrip", false, true),
            sub(3, "por", "Portuguese (Portugal)", "ass", false, false),
            sub(4, "por", "Brazil", "ass", false, false),
            sub(5, "eng", "", "subrip", false, false),
        ];
        // a completa em PT-BR; imagem (PGS) nunca
        assert_eq!(dub_subtitle(&video, &dub).map(|s| s.n), Some(4));
        // sem a PT-BR completa: a PT-PT completa antes da SDH
        assert_eq!(dub_subtitle(&video, &dub[..4]).map(|s| s.n), Some(3));
        assert_eq!(dub_subtitle(&video, &dub[..3]).map(|s| s.n), Some(2));
        // só a forçada: entra (melhor que nada)
        assert_eq!(dub_subtitle(&video, &dub[..2]).map(|s| s.n), Some(1));
        assert!(dub_subtitle(&video, &dub[..1]).is_none());
        // o vídeo já tem português (mesmo de imagem): nada muda
        assert!(dub_subtitle(&[sub(0, "por", "", "hdmv_pgs_subtitle", false, false)], &dub).is_none());
        assert!(dub_subtitle(&[sub(0, "und", "Português", "subrip", false, false)], &dub).is_none());
    }

    #[test]
    fn join_args_add_the_dub_subtitle_after_the_video_ones() {
        let pt = Track { n: 1, lang: "por".into(), title: String::new(), channels: 2 };
        let sync = SyncReport::fixed(2.0, 1.0, vec![]);
        let files = |sub: Option<&str>| JoinFiles { video: "v.mkv".into(), dub: "d.mkv".into(), sub: sub.map(String::from), out: "o.mkv".into(), mp4: false };
        let with = join_args(&files(Some("pt.vtt")), &pt, &sync, 2).join(" ");
        assert!(with.contains("-i v.mkv -i d.mkv -i v.mkv -i pt.vtt -filter_complex [1:a:1]atrim=start=2.000,asetpts=PTS-STARTPTS,aformat=channel_layouts=stereo[dub]"));
        assert!(with.contains("-map 2:s? -map 3:0 -map 2:t?"));
        assert!(with.contains("-c:s:2 srt -metadata:s:s:2 language=por -metadata:s:s:2 title=Português (BR) -disposition:s:2 0"));
        let without = join_args(&files(None), &pt, &sync, 2).join(" ");
        assert!(!without.contains("3:0") && !without.contains("pt.vtt") && !without.contains("s:s:"));
    }

    fn run(bin: &str, args: &[String]) -> Vec<u8> {
        let o = std::process::Command::new(bin).args(args).output().unwrap();
        assert!(o.status.success(), "{bin}: {}", String::from_utf8_lossy(&o.stderr));
        o.stdout
    }

    fn probe_local(file: &str) -> Probed {
        let out = run("ffprobe", &["-v", "error", "-print_format", "json", "-show_format", "-show_streams", file].map(String::from));
        probed(&serde_json::from_slice(&out).unwrap())
    }

    // Com o ffmpeg do PC (sem container): um vídeo sem legenda e uma
    // "dublagem" com o áudio 2 s atrasado e uma legenda PT (fala em 12 s na
    // dublagem = 10 s no vídeo); a mesma extração, ajuste e linha do `join`.
    // cargo test --no-run; depois: binário --ignored joins_dub_subtitle_with_local_ffmpeg
    #[test]
    #[ignore]
    fn joins_dub_subtitle_with_local_ffmpeg() {
        let dir = std::env::temp_dir().join("anubis-teste-legenda");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        std::fs::write(dir.join("pt.srt"), "1\n00:00:01,000 --> 00:00:01,500\nantes do vídeo\n\n2\n00:00:12,000 --> 00:00:14,000\nOlá, mundo\n").unwrap();
        let base = ["-nostdin", "-y", "-loglevel", "error"];
        let video = ["-f", "lavfi", "-i", "testsrc=duration=30:size=320x240:rate=25", "-f", "lavfi", "-i", "sine=frequency=440:duration=30"];
        let (vf, df, srt) = (p("video.mkv"), p("dub.mkv"), p("pt.srt"));
        let video_out = ["-c:v", "mpeg4", "-c:a", "aac", "-metadata:s:a:0", "language=eng", vf.as_str()];
        run("ffmpeg", &base.iter().chain(&video).chain(&video_out).map(|s| s.to_string()).collect::<Vec<_>>());
        let dub = ["-f", "lavfi", "-i", "sine=frequency=660:duration=30", "-i", srt.as_str(), "-map", "0", "-map", "1", "-af", "adelay=2000:all=1"];
        let dub_out = ["-c:a", "aac", "-c:s", "srt", "-metadata:s:a:0", "language=por", "-metadata:s:s:0", "language=por", df.as_str()];
        run("ffmpeg", &base.iter().chain(&dub).chain(&dub_out).map(|s| s.to_string()).collect::<Vec<_>>());

        let (v, d) = (probe_local(&p("video.mkv")), probe_local(&p("dub.mkv")));
        let s = dub_subtitle(&v.subs, &d.subs).expect("legenda PT da dublagem");
        let sync = SyncReport::fixed(2.0, 1.0, vec![]);
        let vtt = crate::subs::retime_vtt(&String::from_utf8_lossy(&run("ffmpeg", &subtitle_args(&p("dub.mkv"), s.n))), sync.offset, sync.speed);
        std::fs::write(dir.join("legenda-pt.vtt"), &vtt).unwrap();
        let files = JoinFiles { video: p("video.mkv"), dub: p("dub.mkv"), sub: Some(p("legenda-pt.vtt")), out: p("out.mkv"), mp4: false };
        let args = join_args(&files, &d.tracks[0], &sync, v.subs.len());
        eprintln!("ffmpeg {}", args.join(" "));
        run("ffmpeg", &args);

        let o = probe_local(&p("out.mkv"));
        eprintln!("legendas do resultado: {:?}", o.subs);
        assert_eq!((o.tracks.len(), o.subs.len()), (2, 1));
        assert_eq!((o.subs[0].lang.as_str(), o.subs[0].title.as_str(), o.subs[0].codec.as_str()), ("por", "Português (BR)", "subrip"));
        // o ffmpeg omite a hora zerada; reescrever sem mudar os tempos normaliza
        let got = crate::subs::retime_vtt(&String::from_utf8_lossy(&run("ffmpeg", &subtitle_args(&p("out.mkv"), 0))), 0.0, 1.0);
        eprintln!("{got}");
        assert!(got.contains("00:00:10.000 --> 00:00:12.000\nOlá, mundo"));
        assert!(!got.contains("antes do vídeo"));
    }

    // Com o ffmpeg do PC: a dublagem PT é a 3ª faixa da origem (0:a:2) e o
    // vídeo tem uma só; o cache tem de sair da 1ª faixa do arquivo juntado
    // (`0:a:0`, já emendada nos 2 trechos), não de `0:a:{pt.n}` (Lazarus
    // E06: "Stream map '' matches no streams"). Binário --ignored caches_joined_dub_with_local_ffmpeg
    #[test]
    #[ignore]
    fn caches_joined_dub_with_local_ffmpeg() {
        let dir = std::env::temp_dir().join("anubis-teste-cache");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let base = ["-nostdin", "-y", "-loglevel", "error"].map(String::from);
        let lavfi = |f: u32| ["-f".into(), "lavfi".into(), "-i".into(), format!("sine=frequency={f}:duration=30")];
        let video = [vec!["-f".into(), "lavfi".into(), "-i".into(), "testsrc=duration=30:size=160x120:rate=25".into()], lavfi(440).to_vec()].concat();
        let tail = ["-c:v", "mpeg4", "-c:a", "aac", "-metadata:s:a:0", "language=jpn"].map(String::from);
        run("ffmpeg", &[base.to_vec(), video, tail.to_vec(), vec![p("video.mkv")]].concat());
        let dub = [lavfi(300), lavfi(440), lavfi(660)].concat();
        let langs = ["-map", "0", "-map", "1", "-map", "2", "-c:a", "aac", "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=jpn", "-metadata:s:a:2", "language=por"].map(String::from);
        run("ffmpeg", &[base.to_vec(), dub, langs.to_vec(), vec![p("dub.mkv")]].concat());

        let (v, d) = (probe_local(&p("video.mkv")), probe_local(&p("dub.mkv")));
        let (pt, _, _) = pick_tracks(&v.tracks, &d.tracks).unwrap();
        assert_eq!(pt, 2);
        // E06: +3,03 s no começo e +3,61 s depois do corte (aqui em 9,8 s)
        let seg = |s, o| Segment { start_video_s: s, offset_s: o };
        let sync = SyncReport { offset: 3.03, speed: 1.0, points: vec![], segments: vec![seg(0.0, 3.03), seg(9.8, 3.61)] };
        let files = JoinFiles { video: p("video.mkv"), dub: p("dub.mkv"), sub: None, out: p("out.mkv"), mp4: false };
        run("ffmpeg", &join_args(&files, &d.tracks[pt], &sync, v.subs.len()));

        // a montagem antiga: o índice da origem no arquivo juntado (2 faixas)
        let old = std::process::Command::new("ffmpeg").args(["-nostdin", "-y", "-loglevel", "error", "-i", &p("out.mkv"), "-map", "0:a:2", "-c", "copy", &p("old.m4a")]).output().unwrap();
        eprintln!("antiga: {}", String::from_utf8_lossy(&old.stderr).lines().next().unwrap_or_default());
        assert!(!old.status.success());

        run("ffmpeg", &crate::dubcache::cache_args(&p("out.mkv"), &p("cache.m4a")));
        let c = probe_local(&p("cache.m4a"));
        assert_eq!((c.tracks.len(), c.tracks[0].lang.as_str()), (1, "por"));
        // a mesma faixa final do arquivo juntado, pacote por pacote; os 2
        // trechos emendados: 9,8 s (3,03-12,83) + 16,59 s (13,41-30) = 26,39 s
        let md5 = |f: &str| run("ffmpeg", &["-nostdin", "-loglevel", "error", "-i", f, "-map", "0:a:0", "-c", "copy", "-f", "hash", "-hash", "md5", "-"].map(String::from));
        assert_eq!(md5(&p("cache.m4a")), md5(&p("out.mkv")));
        assert!((c.duration - 26.39).abs() < 0.05, "{}", c.duration);
        eprintln!("cache: {:?}, {:.2} s", c.tracks[0], c.duration);
    }


    // ------------------------------------------------ detector de saltos

    /// Energia sorteada a cada 10 ms (3-9, log): ataques sem padrão, como
    /// ruído com volume variável.
    fn noise(n: usize, seed: u32) -> Vec<f32> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                3.0 + 6.0 * ((x >> 16) & 0xffff) as f32 / 65535.0
            })
            .collect()
    }

    /// Vídeo de 600 s e dublagem com 3 s a mais no começo e `extra` s a mais
    /// (negativo: a menos) a partir do segundo `at` do vídeo. `quiet`: a
    /// faixa PT tem uma pausa no corte.
    fn jumped(at: usize, extra: isize, quiet: bool) -> (Energies, f64, f64) {
        cuts(600, &[(at, extra)], quiet)
    }

    /// Como `jumped`, com vídeo de `secs` s e vários saltos (em ordem):
    /// (segundo do vídeo, centésimos a mais na dublagem, negativo = a menos).
    fn cuts(secs: usize, jumps: &[(usize, isize)], quiet: bool) -> (Energies, f64, f64) {
        let video = noise(secs * FPS, 1);
        let mut dub = noise(300, 2);
        let (mut from, mut seams) = (0, vec![]);
        for &(at, extra) in jumps {
            let (j, x) = (at * FPS, extra.unsigned_abs());
            dub.extend(&video[from..j]);
            seams.push((dub.len(), x));
            if extra > 0 {
                dub.extend(noise(x, 3));
            }
            from = j + if extra < 0 { x } else { 0 };
        }
        dub.extend(&video[from..]);
        let mut pt = dub.clone();
        for (k, x) in seams.into_iter().filter(|_| quiet) {
            pt[k - 50..k + x + 50].iter_mut().for_each(|e| *e = 0.0);
        }
        let ddur = dub.len() as f64 / FPS as f64;
        (Energies { video, dub, pt }, secs as f64, ddur)
    }

    #[test]
    fn fast_path_keeps_a_fixed_delay() {
        let (e, vdur, ddur) = jumped(300, 0, false);
        let (r, measures) = sync_counted(&e, vdur, ddur).unwrap();
        assert!((r.offset - 3.0).abs() < 0.011 && r.speed == 1.0, "{r:?}");
        // o mesmo relatório de antes da cobertura: atraso fixo, os três pontos
        let fast = fast_probes(&onsets(&e.video), &onsets(&e.dub), vdur);
        let points: Vec<Point> = fast.iter().map(|(at, p)| point(*at, p, 1.0)).collect();
        assert_eq!(format!("{r:?}"), format!("{:?}", SyncReport::fixed(agree(&points).unwrap(), 1.0, points)));
        // tudo concorda: pára cedo (pontas + conferência)
        assert!(measures <= 12, "{measures}");
    }

    #[test]
    fn coverage_finds_opposite_jumps_between_agreeing_points() {
        // +0,6 s no min 6:40 e −0,6 s no min 10:20 (220 s, menos que a
        // cobertura): os pontos de 20/50/80 % medem todos 3 s; o meio do vão
        // de 7 min entre os dois primeiros cai entre os saltos
        let (e, vdur, ddur) = cuts(1440, &[(400, 60), (620, -60)], true);
        let (r, measures) = sync_counted(&e, vdur, ddur).unwrap();
        assert_eq!(r.points.iter().filter(|p| (p.offset - 3.0).abs() < 0.011).count(), 3, "{r:?}");
        assert_eq!(r.segments.len(), 3, "{r:?}");
        let truth = [(0.0, 3.0), (400.0, 3.6), (620.0, 3.0)];
        assert!(r.segments.iter().zip(truth).all(|(s, (at, o))| (s.start_video_s - at).abs() <= 1.0 && (s.offset_s - o).abs() < 0.011), "{r:?}");
        assert!(measures <= 120, "{measures}");
    }

    #[test]
    fn scan_finds_a_jump_and_needs_quiet_to_cut() {
        // 0,67 s a mais na dublagem no min 7 (entre os pontos de 20 % e 50 %)
        let (e, vdur, ddur) = jumped(420, 67, true);
        let r = sync_report(&e, vdur, ddur).unwrap();
        assert_eq!(r.segments.len(), 2, "{r:?}");
        assert!((r.offset - 3.0).abs() < 0.011 && (r.segments[1].offset_s - 3.67).abs() < 0.011, "{r:?}");
        assert!((r.segments[1].start_video_s - 420.0).abs() <= 1.0, "{r:?}");
        // sem pausa na PT em volta do corte: cortaria fala
        let (e, vdur, ddur) = jumped(420, 67, false);
        let err = format!("{:#}", sync_report(&e, vdur, ddur).unwrap_err());
        assert!(err.contains("som contínuo"), "{err}");
        // vídeo com 1,5 s a mais (salto negativo)
        let (e, vdur, ddur) = jumped(420, -150, true);
        let r = sync_report(&e, vdur, ddur).unwrap();
        assert!((r.segments[1].offset_s - 1.5).abs() < 0.011 && (r.segments[1].start_video_s - 420.0).abs() <= 1.0, "{r:?}");
    }

    #[test]
    fn subtitle_follows_the_segments() {
        let segs = [Segment { start_video_s: 0.0, offset_s: 3.0 }, Segment { start_video_s: 480.0, offset_s: 3.67 }];
        let vtt = "WEBVTT\n\n00:01:43.000 --> 00:01:45.000\nantes\n\n00:08:23.670 --> 00:08:25.670\ndepois\n";
        let s = crate::subs::retime_vtt_with(vtt, &|t| crate::syncscan::dub_to_video(t, &segs, 1.0));
        assert!(s.contains("00:01:40.000 --> 00:01:42.000\nantes"), "{s}");
        assert!(s.contains("00:08:20.000 --> 00:08:22.000\ndepois"), "{s}");
    }

    #[test]
    fn join_filter_by_segments() {
        let pt = Track { n: 1, lang: "por".into(), title: String::new(), channels: 2 };
        let seg = |s, o| Segment { start_video_s: s, offset_s: o };
        // um trecho: o filtro de sempre
        assert_eq!(dub_chain(&pt, &SyncReport::fixed(-1.5, 1.0, vec![])), "adelay=delays=1500:all=1,aformat=channel_layouts=stereo");
        let sync = SyncReport { offset: 3.0, speed: 1.0, points: vec![], segments: vec![seg(0.0, 3.0), seg(480.0, 3.67), seg(720.0, 2.17)] };
        assert_eq!(
            dub_chain(&pt, &sync),
            "asplit=3[p0][p1][p2]\
             ;[p0]atrim=start=3.000:end=483.000,asetpts=PTS-STARTPTS,afade=t=out:st=479.970:d=0.03[q0]\
             ;[p1]atrim=start=483.670:end=723.670,asetpts=PTS-STARTPTS,afade=t=in:d=0.03,afade=t=out:st=239.970:d=0.03[q1]\
             ;[p2]atrim=start=723.670,asetpts=PTS-STARTPTS,afade=t=in:d=0.03,adelay=delays=1500:all=1[q2]\
             ;[q0][q1][q2]concat=n=3:v=0:a=1,aformat=channel_layouts=stereo"
        );
        // velocidade antes dos trechos; os cortes no tempo já acelerado
        let sync = SyncReport { offset: 2.0, speed: 0.5, points: vec![], segments: vec![seg(0.0, 2.0), seg(100.0, 3.0)] };
        assert!(dub_chain(&pt, &sync).starts_with("atempo=0.500000000,asplit=2[p0][p1];[p0]atrim=start=4.000:end=104.000,"));
    }

    /// Como `jumped` (+0,67 s no segundo `at`), com o vídeo calado de 416 a
    /// 424 s e o pedaço da dublagem que cai nele (com o trecho a mais) também.
    fn silent_gap(at: usize) -> (Energies, f64, f64) {
        let (mut e, vdur, ddur) = jumped(at, 67, false);
        e.video[41_600..42_400].fill(0.0);
        e.dub[41_900..42_767].fill(0.0);
        e.pt = e.dub.clone();
        (e, vdur, ddur)
    }

    #[test]
    fn a_jump_inside_silence_is_cut_in_the_middle() {
        // o salto em qualquer ponto do vão calado: aceito, corte no meio dele
        for at in [418, 420, 422] {
            let (e, vdur, ddur) = silent_gap(at);
            let r = sync_report(&e, vdur, ddur).unwrap();
            assert_eq!(r.segments.len(), 2, "{at}: {r:?}");
            let cut = r.segments[1].start_video_s;
            assert!((r.segments[1].offset_s - 3.67).abs() < 0.011 && (417.0..=423.0).contains(&cut), "{at}: {r:?}");
        }
        // um som curto da PT dentro do vão: o lugar do corte importa, recusa
        let (mut e, vdur, ddur) = silent_gap(420);
        e.pt[42_100..42_120].fill(8.0);
        let err = format!("{:#}", sync_report(&e, vdur, ddur).unwrap_err());
        assert!(err.contains("sem som em comum"), "{err}");
    }

    #[test]
    fn scan_refuses_unrelated_audio() {
        let (mut e, vdur, ddur) = jumped(420, 67, true);
        e.dub = noise(e.dub.len(), 9);
        assert!(sync_report(&e, vdur, ddur).is_err());
    }

    #[test]
    fn decodes_each_track_once() {
        // dublagem dual: comparada (1) e PT (0) da mesma entrada
        assert_eq!(decode_plan(false, 0, 1, 0), (vec![(0, 0), (1, 1), (1, 0)], [0, 1, 2]));
        // a PT é a comparada: duas faixas só
        assert_eq!(decode_plan(false, 0, 0, 0), (vec![(0, 0), (1, 0)], [0, 1, 1]));
        // dubsync: o mesmo arquivo
        assert_eq!(decode_plan(true, 1, 0, 0), (vec![(0, 1), (0, 0)], [0, 1, 1]));
        let a = decode_args(&["v.mkv".into(), "d.mkv".into()], &[(0, 0), (1, 1)], 100.0).join(" ");
        assert!(a.contains("-threads 1 -i v.mkv -threads 1 -i d.mkv"), "{a}");
        assert!(a.contains("[1:a:1]aformat=sample_fmts=s16:sample_rates=8000:channel_layouts=mono,apad[c1];[c0][c1]amerge=inputs=2[m]"), "{a}");
        assert!(a.ends_with("-map [m] -t 100.000 -f s16le pipe:1"));
        // quadro intercalado: canal 0 em silêncio, canal 1 alto
        let mut out = vec![vec![], vec![]];
        let chunk: Vec<u8> = (0..160).flat_map(|i| if i % 2 == 0 { 0i16 } else { 1000 }.to_le_bytes()).collect();
        push_frame(&mut out, &chunk);
        assert_eq!(out[0], vec![0.0]);
        assert!((out[1][0] - (1_000_001f64).ln() as f32).abs() < 1e-4);
    }

    /// Decodifica com o ffmpeg do PC, pela mesma linha do `sync_energies`.
    fn decode_local(video: &str, dub: &str, secs: f64) -> Energies {
        let bytes = run("ffmpeg", &decode_args(&[video.into(), dub.into()], &[(0, 0), (1, 0)], secs));
        let mut out = vec![vec![], vec![]];
        bytes.chunks_exact(RATE / FPS * 4).for_each(|c| push_frame(&mut out, c));
        let dub = out.pop().unwrap();
        Energies { video: out.pop().unwrap(), pt: dub.clone(), dub }
    }

    fn laz(name: &str) -> String {
        let dir = std::env::var("ANUBIS_LAZ").unwrap_or_else(|_| std::env::temp_dir().join("laz").to_string_lossy().into_owned());
        format!("{dir}/{name}")
    }

    // Calibração com áudio real (Lazarus S01E02: PT já sincronizado com o
    // japonês; ver scripts no relatório). ANUBIS_LAZ=pasta binário --ignored calibrates_scan_thresholds --nocapture
    #[test]
    #[ignore]
    fn calibrates_scan_thresholds() {
        let t0 = std::time::Instant::now();
        let e = decode_local(&laz("e02_jpn.wav"), &laz("e02_por.wav"), 1437.0);
        eprintln!("decodificado em {:.1} s", t0.elapsed().as_secs_f64());
        let (v, d) = (onsets(&e.video), onsets(&e.dub));
        for len in [20.0, 40.0] {
            let right: Vec<f32> = (6..137).filter_map(|i| crate::syncscan::probe(&v, &d, i as f64 * 10.0, len, 0.0, 12.0)).map(|p| p.sharpness).collect();
            let wrong: Vec<f32> = (6..137).filter_map(|i| crate::syncscan::probe(&v, &d, i as f64 * 10.0, len, 40.0, 12.0)).map(|p| p.sharpness).collect();
            let off: Vec<f32> = (6..137).filter_map(|i| crate::syncscan::probe(&v, &d, i as f64 * 10.0, len, 0.0, 12.0)).filter(|p| p.offset.abs() > 0.1).map(|p| p.sharpness).collect();
            let q = |x: &[f32], f: f64| crate::syncscan::percentile(x, f);
            eprintln!(
                "janela {len} s: certas p5 {:.1} p10 {:.1} p50 {:.1} | deslocadas p50 {:.1} p95 {:.1} máx {:.1} | nitidez das que erraram o atraso: máx {:.1}",
                q(&right, 0.05),
                q(&right, 0.1),
                q(&right, 0.5),
                q(&wrong, 0.5),
                q(&wrong, 0.95),
                q(&wrong, 1.0),
                q(&off, 1.0)
            );
        }
        let q = |f: f64| crate::syncscan::percentile(&e.pt, f);
        eprintln!("energia PT: p5 {:.1} p10 {:.1} p15 {:.1} p25 {:.1} p50 {:.1} p90 {:.1}", q(0.05), q(0.1), q(0.15), q(0.25), q(0.5), q(0.9));
        for at in [462.6, 718.0, 900.0] {
            let k = (at * FPS as f64) as usize;
            let min = e.pt[k - 100..k + 100].windows(7).map(|w| w.iter().copied().fold(f32::MIN, f32::max)).fold(f32::MAX, f32::min);
            eprintln!("{at} s: menor energia (máx em 70 ms) a ±1 s: {min:.1}");
        }
    }


    /// Trechos achados × verdade: atrasos a ±0,1 s, posição do corte a ±1 s.
    fn segments_match(r: &SyncReport, truth: &[(f64, f64)]) -> bool {
        segments_near(r, truth, 1.0)
    }

    /// Como `segments_match`, com o corte a ±`secs` s.
    fn segments_near(r: &SyncReport, truth: &[(f64, f64)], secs: f64) -> bool {
        r.segments.len() == truth.len() && r.segments.iter().zip(truth).all(|(s, (at, o))| (s.start_video_s - at).abs() <= secs && (s.offset_s - o).abs() <= 0.1)
    }

    // Os casos de verdade conhecida (gerados com ffmpeg a partir do PT real do
    // Lazarus S01E02; o japonês faz o papel do vídeo). ANUBIS_LAZ=pasta
    // binário --ignored detects_jumps_in_real_audio --nocapture
    #[test]
    #[ignore]
    fn detects_jumps_in_real_audio() {
        let vdur: f64 = 1435.968;
        let mut failed = vec![];
        for (case, ddur) in [("c_fast", 1438.968f64), ("c_drift", 1380.159), ("c_pos", 1439.638), ("c_neg", 1437.468), ("c_two", 1438.138), ("c_speech", 1439.638), ("c_dialog", 1439.638), ("c_noise", 1438.968), ("c_pair", 1438.968)] {
            let t0 = std::time::Instant::now();
            let e = decode_local(&laz("e02_jpn.wav"), &laz(&format!("{case}.wav")), vdur.max(ddur) + 1.0);
            let decoded = t0.elapsed().as_secs_f64();
            let counted = sync_counted(&e, vdur, ddur);
            let measures = counted.as_ref().map_or(0, |(_, n)| *n);
            let r = counted.map(|(r, _)| r);
            eprintln!(
                "{case}: decodificado {decoded:.1} s, detecção {:.2} s, {measures} janelas → {}",
                t0.elapsed().as_secs_f64() - decoded,
                r.as_ref().map_or_else(|e| format!("{e:#}"), |r| r.segments.iter().map(|s| format!("{:+.2} s desde {:.2} s", s.offset_s, s.start_video_s)).collect::<Vec<_>>().join("; "))
            );
            let msg = r.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_default();
            let ok = match case {
                "c_fast" => r.as_ref().is_ok_and(|r| (r.offset - 3.0).abs() <= 0.1),
                "c_drift" => r.as_ref().is_ok_and(|r| (r.offset - 3.0).abs() <= 0.1 && (r.speed - 24000.0 / 1001.0 / 25.0).abs() < 1e-6),
                "c_speech" => msg.contains("som contínuo"),
                "c_noise" => r.is_err(),
                "c_dialog" => msg.contains("sem som em comum"),
                // verdade: atrasos 3,0 (+0,01 do próprio E02) → 3,67 em 6:23,55; → −1,5 em 11:06,6
                "c_pos" => r.as_ref().is_ok_and(|r| segments_match(r, &[(0.0, 3.0), (383.55, 3.67)])),
                "c_neg" => r.as_ref().is_ok_and(|r| segments_match(r, &[(0.0, 3.0), (666.6, 1.5)])),
                // +0,6 s em 6:23,55 e −0,6 s em 9:51,7 (208 s depois, menos que a
                // cobertura): os três pontos concordam. O −0,6 s cai numa pausa
                // seguida de fala sem som em comum: o quadro a quadro só o põe
                // em 9:54,2 (incerteza de até 4 s, `MAX_UNCERTAIN`)
                "c_pair" => r.as_ref().is_ok_and(|r| segments_near(r, &[(0.0, 3.0), (383.55, 3.6), (591.7, 3.0)], 4.0)),
                _ => r.as_ref().is_ok_and(|r| segments_match(r, &[(0.0, 3.0), (383.55, 3.67), (666.6, 2.17)])),
            };
            if !ok {
                failed.push(case);
            }
        }
        assert!(failed.is_empty(), "falharam: {failed:?}");
    }


    // O filtro do `join` aplicado com o ffmpeg do PC à "dublagem" de cada
    // caso; o resultado, medido de novo contra o vídeo em janelas de 20 s a
    // cada 30 s, tem de estar a ≤ 0,1 s em todas as confiáveis (nitidez ≥ 10;
    // com 5, duas janelas isoladas da dublagem esticada pelo atempo deram
    // picos errados) longe dos cortes.
    // ANUBIS_LAZ=pasta binário --ignored joined_segments_resync --nocapture
    #[test]
    #[ignore]
    fn joined_segments_resync_with_local_ffmpeg() {
        let vdur: f64 = 1435.968;
        let pt = Track { n: 0, lang: "por".into(), title: String::new(), channels: 1 };
        for (case, ddur) in [("c_pos", 1439.638f64), ("c_neg", 1437.468), ("c_two", 1438.138), ("c_drift", 1380.159), ("c_fast", 1438.968), ("c_pair", 1438.968)] {
            let e = decode_local(&laz("e02_jpn.wav"), &laz(&format!("{case}.wav")), vdur.max(ddur) + 1.0);
            let sync = sync_report(&e, vdur, ddur).unwrap();
            let out = std::env::temp_dir().join(format!("anubis-juntado-{case}.wav")).to_string_lossy().into_owned();
            let filter = format!("[0:a:0]{}[dub]", dub_chain(&pt, &sync));
            run("ffmpeg", &["-nostdin", "-y", "-loglevel", "error", "-i", &laz(&format!("{case}.wav")), "-filter_complex", &filter, "-map", "[dub]", "-ar", "8000", &out].map(String::from));
            let j = decode_local(&laz("e02_jpn.wav"), &out, vdur + 1.0);
            let (v, d) = (onsets(&j.video), onsets(&j.dub));
            let cuts: Vec<f64> = sync.segments.iter().skip(1).map(|s| s.start_video_s).collect();
            let far = |at: f64| cuts.iter().all(|c| (c - at).abs() > 12.0);
            let residual: Vec<f64> = (2..47)
                .map(|i| f64::from(i) * 30.0)
                .filter(|at| far(*at))
                .filter_map(|at| crate::syncscan::probe(&v, &d, at - 10.0, 20.0, 0.0, 3.0))
                .filter(|p| p.sharpness >= MIN_SHARPNESS)
                .map(|p| p.offset)
                .collect();
            let worst = residual.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            eprintln!("{case}: {} — {} janelas confiáveis, pior resíduo {worst:.3} s; {:?}", describe_segments(&sync.segments), residual.len(), residual);
            assert!(residual.len() >= 10 && worst <= 0.1, "{case}");
        }
    }

    /// Vídeo, dublagem comparada e PT (onde cortar) de três WAVs mono, pela
    /// mesma linha do `sync_energies`.
    fn decode_three(video: &str, dub: &str, pt: &str, secs: f64) -> Energies {
        let bytes = run("ffmpeg", &decode_args(&[video.into(), dub.into(), pt.into()], &[(0, 0), (1, 0), (2, 0)], secs));
        let mut out = vec![vec![]; 3];
        bytes.chunks_exact(RATE / FPS * 6).for_each(|c| push_frame(&mut out, c));
        let (pt, dub) = (out.pop().unwrap(), out.pop().unwrap());
        Energies { video: out.pop().unwrap(), dub, pt }
    }

    fn e13(name: &str) -> String {
        let dir = std::env::var("ANUBIS_E13").unwrap_or_else(|_| std::env::temp_dir().join("e13").to_string_lossy().into_owned());
        format!("{dir}/{name}")
    }

    // Par real do Lazarus S01E13 (biblioteca Cryon BD × ToonsHub MAX), que
    // recusava com um falso "+0,18 s entre 21:54,6 e 22:10,1" na música de
    // encerramento. Verdade (C0, xcorr da onda): +3,01 s até 11:41 e +3,68 s
    // depois (degrau num trecho calado de 11:41 a 11:44), constante até o fim.
    // O detector acha o degrau pelo quadro (os segundos de 11:42,0-11:43,0 e
    // 11:43,0-11:44,0 confirmam cada atraso: vão de 0 s, a regra do vão calado
    // não entra) e corta no ponto quieto da PT, 11:42,7.
    // WAVs mono 8 kHz em ANUBIS_E13 (ou $TMPDIR/e13): lib_jpn, lib_eng,
    // dub_eng, dub_por. Binário --ignored e13_real_pair --nocapture
    #[test]
    #[ignore]
    fn e13_real_pair() {
        // o registro do detector (qual regra aceitou cada salto) na saída do teste
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let (vdur, ddur) = (1436.045, 1452.48);
        let pt = Track { n: 0, lang: "por".into(), title: String::new(), channels: 1 };
        let mut failed = vec![];
        // o que o `pick_tracks` escolhe (inglês × inglês) e o japonês × PT
        for (video, dub) in [("lib_eng", "dub_eng"), ("lib_jpn", "dub_por")] {
            let t0 = std::time::Instant::now();
            let e = decode_three(&e13(&format!("{video}.wav")), &e13(&format!("{dub}.wav")), &e13("dub_por.wav"), ddur + 1.0);
            let decoded = t0.elapsed().as_secs_f64();
            let counted = sync_counted(&e, vdur, ddur);
            let measures = counted.as_ref().map_or(0, |(_, n)| *n);
            let r = counted.map(|(r, _)| r);
            let said = r.as_ref().map_or_else(|e| format!("{e:#}"), |r| r.segments.iter().map(|s| format!("{:+.3} s desde {:.2} s", s.offset_s, s.start_video_s)).collect::<Vec<_>>().join("; "));
            eprintln!("{video} × {dub}: decodificado {decoded:.1} s, detecção {:.2} s, {measures} janelas → {said}", t0.elapsed().as_secs_f64() - decoded);
            let Ok(sync) = r else {
                failed.push(video);
                continue;
            };
            // o corte no meio de 11:41-11:44 (±3 s), nenhum perto do min 22
            if !segments_near(&sync, &[(0.0, 3.01), (702.5, 3.68)], 3.0) {
                failed.push(video);
                continue;
            }
            // a PT juntada por trechos, medida de novo contra o vídeo
            let out = std::env::temp_dir().join(format!("anubis-juntado-e13-{video}.wav")).to_string_lossy().into_owned();
            let filter = format!("[0:a:0]{}[dub]", dub_chain(&pt, &sync));
            run("ffmpeg", &["-nostdin", "-y", "-loglevel", "error", "-i", &e13("dub_por.wav"), "-filter_complex", &filter, "-map", "[dub]", "-ar", "8000", &out].map(String::from));
            let j = decode_local(&e13("lib_jpn.wav"), &out, vdur + 1.0);
            let (v, d) = (onsets(&j.video), onsets(&j.dub));
            let cut = sync.segments[1].start_video_s;
            let residual: Vec<f64> = (2..47)
                .map(|i| f64::from(i) * 30.0)
                .filter(|at| (at - cut).abs() > 12.0)
                .filter_map(|at| crate::syncscan::probe(&v, &d, at - 10.0, 20.0, 0.0, 3.0))
                .filter(|p| p.sharpness >= MIN_SHARPNESS)
                .map(|p| p.offset)
                .collect();
            let worst = residual.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            eprintln!("  junção (PT × japonês): {} janelas confiáveis, pior resíduo {worst:.3} s", residual.len());
            if residual.len() < 10 || worst > 0.1 {
                failed.push(video);
            }
        }
        assert!(failed.is_empty(), "falharam: {failed:?}");
    }

    #[test]
    fn picks_the_dub_and_the_matching_original() {
        let t = |n, lang: &str, title: &str| Track { n, lang: lang.into(), title: title.into(), channels: 6 };
        // dual áudio: compara o inglês da dublagem com o inglês do vídeo
        assert_eq!(pick_tracks(&[t(0, "eng", ""), t(1, "spa", "")], &[t(0, "por", ""), t(1, "eng", "")]).unwrap(), (0, 1, 0));
        // só a dublagem, sem idioma marcado
        assert_eq!(pick_tracks(&[t(0, "eng", "")], &[t(0, "", "")]).unwrap(), (0, 0, 0));
        // idioma só no título
        assert_eq!(pick_tracks(&[t(0, "fre", "")], &[t(0, "und", "Original"), t(1, "und", "Português Dublado")]).unwrap(), (1, 1, 0));
        assert!(pick_tracks(&[t(0, "eng", "")], &[t(0, "eng", ""), t(1, "spa", "")]).is_err());
    }
}

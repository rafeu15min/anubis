//! Faixas de áudio pelo começo do próprio torrent: para as poucas versões
//! mais prováveis ("Multi-Audio" no nome) que o Anime Tosho não respondeu ou
//! não tem, baixa só o começo do vídeo (o cabeçalho do MKV lista as faixas
//! e os idiomas) e lê com o ffprobe — o mesmo `add_torrent`/`probe_file`
//! da dublagem avulsa. O que achar vai para o cache de faixas
//! (`tosho::remember`); falha é "não sei", nunca barra a versão.

use crate::orchestrator::Orchestrator;
use crate::tosho::{Lookup, Tracks};
use anyhow::{Context, Result, anyhow, bail};
use librqbit::ManagedTorrent;
use librqbit::api::TorrentIdOrHash;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tracing::info;

/// o bastante para o cabeçalho de um MKV (faixas antes dos anexos e do vídeo)
const HEAD_BYTES: u64 = 8 << 20;
/// esperar o .torrent / os metadados do magnet
const ADD_WAIT: Duration = Duration::from_secs(60);
/// esperar o começo do vídeo e o ffprobe
const READ_WAIT: Duration = Duration::from_secs(90);

/// Vale baixar o começo: tem hash, ainda sem faixas, diz ter vários áudios e
/// alguém semeando (sem fontes o prazo só se esgota).
fn worth_probing(r: &Value, look: &Lookup) -> bool {
    let Some(h) = crate::tosho::info_hash(r) else { return false };
    !look.tracks.contains_key(&h) && crate::stream::multi_audio(r["title"].as_str().unwrap_or_default()) && r["seeders"].as_i64().unwrap_or(0) > 0
}

impl Orchestrator {
    /// As 3 versões mais prováveis sem faixas (ao mesmo tempo): o que o
    /// ffprobe achar entra em `look` (sai de `pending`) e no cache. Com uma
    /// dublagem já vista nas faixas, não baixa nada.
    pub(crate) async fn probe_heads(&self, releases: &[&Value], look: &mut Lookup, episode: (i64, i64)) {
        let mut list: Vec<&Value> = releases.iter().copied().filter(|r| worth_probing(r, look)).collect();
        if list.is_empty() || look.tracks.values().any(Tracks::portuguese_audio) {
            return;
        }
        crate::stream::by_probability(&mut list);
        let started = Instant::now();
        let mut top = list.into_iter();
        let found = tokio::join!(self.probe_one(top.next(), episode), self.probe_one(top.next(), episode), self.probe_one(top.next(), episode));
        let found: Vec<(String, Tracks)> = [found.0, found.1, found.2].into_iter().flatten().collect();
        info!("faixas pelo começo do torrent: {} com idioma em {:.1?}", found.len(), started.elapsed());
        for (hash, tracks) in found {
            self.tosho.remember(&hash, tracks.clone()).await;
            look.pending.remove(&hash);
            look.tracks.insert(hash, tracks);
        }
    }

    async fn probe_one(&self, r: Option<&Value>, episode: (i64, i64)) -> Option<(String, Tracks)> {
        let r = r?;
        let hash = crate::tosho::info_hash(r)?;
        let title = r["title"].as_str().unwrap_or_default();
        match self.probe_head(r, &hash, episode).await {
            Ok(t) => {
                info!("faixas pelo começo do torrent ({title}): {:?}", t.audio);
                Some((hash, t))
            }
            Err(e) => {
                info!("faixas pelo começo do torrent ({title}): não sei ({e:#})");
                None
            }
        }
    }

    /// Baixa o começo, lê as faixas e sempre tira o torrent e a pasta.
    async fn probe_head(&self, r: &Value, hash: &str, episode: (i64, i64)) -> Result<Tracks> {
        let streamer = self.streamer()?;
        // um torrent já em uso (assistir agora, dublagem) não pode ser apagado daqui
        if streamer.find_handle(hash).is_some() {
            bail!("torrent já em uso no librqbit");
        }
        let dir = self.cfg.stream.as_ref().context("configure [stream]")?.download_dir.join(format!(".anubis-faixas-{hash}"));
        let source = tokio::time::timeout(ADD_WAIT, self.fetch_source(r)).await.context("o .torrent não veio a tempo")??;
        let handle = self.add_torrent(&source, &dir, ADD_WAIT).await;
        let tracks = match &handle {
            Ok(h) => tokio::time::timeout(READ_WAIT, self.read_tracks(h, &dir, episode)).await.context("o começo do vídeo não chegou a tempo").and_then(|t| t),
            Err(e) => Err(anyhow!("{e:#}")),
        };
        if let Ok(h) = &handle {
            let _ = streamer.api.session().delete(TorrentIdOrHash::Id(h.id()), true).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
        tracks
    }

    /// Só o vídeo do episódio, só os primeiros `HEAD_BYTES` (o librqbit
    /// prioriza as peças lidas); pausa e passa o pedaço ao ffprobe.
    async fn read_tracks(&self, h: &Arc<ManagedTorrent>, dir: &Path, episode: (i64, i64)) -> Result<Tracks> {
        let api = &self.streamer()?.api;
        let (file_id, _, rel) = h.with_metadata(|m| crate::stream::video_file(&m.file_infos, Some(episode)))?.context("o torrent não tem vídeo")?;
        if h.with_metadata(|m| m.file_infos.len())? > 1 {
            api.api_torrent_action_update_only_files(TorrentIdOrHash::Id(h.id()), &HashSet::from([file_id])).await?;
        }
        let mut head = Vec::new();
        h.clone().stream(file_id).await?.take(HEAD_BYTES).read_to_end(&mut head).await?;
        let _ = api.api_torrent_action_pause(TorrentIdOrHash::Id(h.id())).await;
        let path = head_path(dir, &rel);
        tokio::fs::write(&path, head).await.with_context(|| format!("gravando {}", path.display()))?;
        let probed = self.probe_file(&path).await?;
        Tracks::from_probe(probed.tracks.iter().map(|t| (t.lang.as_str(), t.title.as_str()))).context("nenhuma faixa de áudio diz o idioma")
    }
}

/// Onde gravar o começo (com a extensão do vídeo: o ffprobe usa).
fn head_path(dir: &Path, rel: &Path) -> PathBuf {
    let ext = rel.extension().and_then(|e| e.to_str()).unwrap_or("mkv");
    dir.join(format!("cabecalho-anubis.{ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn probes_only_likely_releases_without_tracks() {
        let h = |c: char| c.to_string().repeat(40);
        let r = |c: char, t: &str, s: i64| json!({ "title": t, "seeders": s, "infoHash": h(c) });
        let mut look = Lookup::default();
        look.tracks.insert(h('a'), Tracks::default());
        assert!(!worth_probing(&r('a', "X S01E13 MULTi (Multi-Audio)", 9), &look), "já tem faixas");
        assert!(worth_probing(&r('b', "X S01E13 MULTi (Multi-Audio)", 9), &look));
        assert!(!worth_probing(&r('c', "X S01E13 (Multi-Subs)", 9), &look), "sem indício de vários áudios");
        assert!(!worth_probing(&r('d', "X S01E13 [MultiAudio]", 0), &look), "sem fontes");
        assert!(!worth_probing(&json!({ "title": "X [Multi-Audio]", "seeders": 3 }), &look), "sem hash");
        assert_eq!(head_path(Path::new("/d"), Path::new("P/ep.mp4")), PathBuf::from("/d/cabecalho-anubis.mp4"));
    }
}

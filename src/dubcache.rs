//! Guarda a faixa PT-BR já sincronizada de um "Juntar dublagem" bem-sucedido
//! — pela melhor qualidade de áudio já vista, não a qualidade do vídeo que a
//! trouxe (uma dublagem achada num 144p vale tanto quanto achada num
//! Blu-ray). Deixa reaproveitar essa faixa quando o vídeo trocar depois
//! (upgrade de qualidade do Sonarr/Radarr) sem buscar nada nos indexadores:
//! resincroniza e junta com as mesmas ferramentas do "Juntar dublagem"
//! (`probe_file`, `pick_tracks`, `check_sync`, `join`, todas em `mux.rs`) —
//! aqui só decide qual faixa guardar e onde.

use crate::mux::{Track, aac_layout};
use crate::orchestrator::Orchestrator;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;
use tracing::warn;

const STATE_FILE: &str = "dublagens.json";
const AUDIO_DIR: &str = "dublagens";

/// Qualidade de uma faixa dublada: canais pesam mais que bitrate (5.1 vale
/// mais que estéreo mesmo com bitrate um pouco menor) — a ordem dos campos
/// decide o `Ord` derivado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AudioQuality {
    pub channels: u32,
    pub bitrate_kbps: u32,
}

impl AudioQuality {
    /// A mesma conta do `join`/`fix_dub`: o layout AAC que os canais da
    /// faixa usam, já que é nesse layout que ela foi gravada.
    fn of(channels: u32) -> Self {
        let (_, ch) = aac_layout(channels);
        Self { channels: ch, bitrate_kbps: (ch * 64).max(128) }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedDub {
    pub quality: AudioQuality,
    pub source_title: String,
    pub cached_at: i64,
}

#[derive(Default)]
pub struct DubCache {
    state: Mutex<Option<HashMap<String, CachedDub>>>,
}

/// Pasta dos áudios guardados (montada também no container do ffmpeg, `mux.rs: media_tool`).
pub(crate) fn cache_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(AUDIO_DIR)
}

/// Onde o áudio de `key` ("movie:123"/"episode:456") fica no disco.
fn audio_path(state_dir: &Path, key: &str) -> PathBuf {
    cache_dir(state_dir).join(format!("{}.m4a", key.replace(':', "_")))
}

impl Orchestrator {
    async fn load_dubcache(&self) {
        let mut st = self.dubcache.state.lock().await;
        if st.is_some() {
            return;
        }
        let path = self.streamer().map(|s| s.state_dir.join(STATE_FILE));
        *st = Some(path.ok().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default());
    }

    async fn save_dubcache(&self) {
        let Ok(streamer) = self.streamer() else { return };
        let Some(state) = self.dubcache.state.lock().await.clone() else { return };
        crate::disk::save_json_or_warn(&streamer.state_dir.join(STATE_FILE), &state).await;
    }

    /// A dublagem guardada deste título (áudio já sincronizado numa junção
    /// anterior), com o caminho de onde lê o arquivo — `None` sem cache.
    pub(crate) async fn cached_dub(&self, key: &str) -> Option<(CachedDub, PathBuf)> {
        self.load_dubcache().await;
        let entry = self.dubcache.state.lock().await.as_ref()?.get(key)?.clone();
        let path = audio_path(&self.streamer().ok()?.state_dir, key);
        Some((entry, path))
    }

    /// Guarda a dublagem de `file` (um "Juntar dublagem" recém-feito; `track`,
    /// a faixa PT da origem, só dá a qualidade) se a qualidade for igual ou
    /// melhor que a já guardada; senão, ignora — nunca troca uma dublagem boa por uma pior só porque o vídeo mudou.
    pub(crate) async fn cache_dub(&self, key: &str, file: &Path, track: &Track, source_title: &str) {
        let quality = AudioQuality::of(track.channels);
        self.load_dubcache().await;
        let current = self.dubcache.state.lock().await.as_ref().and_then(|s| s.get(key)).map(|c| c.quality);
        if current.is_some_and(|c| c >= quality) {
            return;
        }
        let Ok(streamer) = self.streamer() else { return };
        let path = audio_path(&streamer.state_dir, key);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = self.extract_audio_track(file, &path).await {
            warn!("cache de dublagem ({source_title}): {e:#}");
            return;
        }
        let mut st = self.dubcache.state.lock().await;
        if let Some(s) = st.as_mut() {
            s.insert(key.to_owned(), CachedDub { quality, source_title: source_title.to_owned(), cached_at: chrono::Utc::now().timestamp() });
        }
        drop(st);
        self.save_dubcache().await;
    }

    /// Só copia a faixa de áudio pro cache — ela já é AAC (o `join`
    /// recodificou), então não precisa recodificar de novo.
    async fn extract_audio_track(&self, file: &Path, out: &Path) -> Result<()> {
        let ffmpeg = self.streamer()?.transcode.ffmpeg.clone();
        let args = cache_args(&self.tool_path(file)?, &self.tool_path(out)?);
        let res = self.media_tool(&ffmpeg, None).await?.args(&args).kill_on_drop(true).output().await?;
        if !res.status.success() {
            bail!("ffmpeg (extrair faixa pro cache): {}", String::from_utf8_lossy(&res.stderr).trim());
        }
        Ok(())
    }
}

/// A linha do ffmpeg que copia a dublagem do arquivo juntado pro cache. No
/// arquivo do `join` ela é sempre a 1ª faixa de áudio (`0:a:0`, já
/// sincronizada e, com vários trechos, já emendada) — o `Track.n` da origem
/// não vale aqui: apontava para outra faixa ou para nenhuma.
pub(crate) fn cache_args(input: &str, out: &str) -> Vec<String> {
    ["-nostdin", "-y", "-loglevel", "error", "-i", input, "-map", "0:a:0", "-c", "copy", out].map(String::from).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_the_first_audio_of_the_joined_file() {
        assert_eq!(cache_args("in.mkv", "out.m4a").join(" "), "-nostdin -y -loglevel error -i in.mkv -map 0:a:0 -c copy out.m4a");
    }
}

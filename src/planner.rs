//! Planejamento da limpeza: decide O QUE apagar, sem apagar nada.
//!
//! Regras (combinadas com o Rafeu):
//! - só age com o disco acima de `start_percent`, e para ao chegar em `stop_percent`;
//! - apaga primeiro o que já foi visto até o fim (filme com a flag "assistido" do
//!   Jellyfin; temporada com 75 % dos episódios vistos, incluindo os primeiros e os
//!   últimos), e depois o resto, do mais antigo para o mais novo, pela data em que
//!   entrou na biblioteca. Série que não atinge a regra de "vista" cai no resto;
//! - pula o que chegou há menos de `min_age`, o que está sendo assistido e as
//!   séries com algum episódio em andamento.
//!
//! Hardlinks: o vídeo da biblioteca e o arquivo do torrent são o MESMO dado
//! no disco (mesmo inode). Apagar só um dos nomes não libera nada — então o
//! plano apaga a biblioteca E remove o torrent, e só conta como espaço
//! liberado o que perder todos os nomes.

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

/// (dispositivo, inode): identifica o dado no disco, seja qual for o nome.
pub type Inode = (u64, u64);

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Usage {
    pub total: u64,
    pub avail: u64,
}

impl Usage {
    pub fn used_percent(&self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        100.0 * (self.total - self.avail) as f64 / self.total as f64
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum MediaRef {
    Episode { file_id: i64, series_id: i64, episode_ids: Vec<i64> },
    Movie { file_id: i64, movie_id: i64 },
}

impl MediaRef {
    /// Agrupamento para proteção: uma série inteira, ou o próprio filme.
    fn group(&self) -> Group {
        match self {
            MediaRef::Episode { series_id, .. } => Group::Series(*series_id),
            MediaRef::Movie { movie_id, .. } => Group::Movie(*movie_id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Group {
    Series(i64),
    Movie(i64),
}

/// Um vídeo da biblioteca (Sonarr/Radarr), já com o que o disco diz dele.
#[derive(Debug, Clone, Serialize)]
pub struct Media {
    pub media: MediaRef,
    pub title: String,
    pub path: PathBuf,
    pub size: u64,
    pub added: DateTime<Utc>,
    #[serde(skip)]
    pub inode: Inode,
    /// quantos nomes (hardlinks) o dado tem no disco
    pub nlink: u64,
    /// (temporada, primeiro episódio do arquivo); `None` para filme
    #[serde(skip)]
    pub slot: Option<(i64, i64)>,
}

#[derive(Debug, Clone)]
pub struct TorrentFile {
    pub inode: Inode,
    pub size: u64,
    pub nlink: u64,
}

#[derive(Debug, Clone)]
pub struct Torrent {
    pub hash: String,
    pub name: String,
    pub files: Vec<TorrentFile>,
}

/// O que está sendo assistido agora ou está pela metade (Jellyfin).
#[derive(Debug, Default)]
pub struct Watching {
    pub paths: HashSet<PathBuf>,
    /// vídeos que algum usuário do Jellyfin já viu até o fim
    pub played: HashSet<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
pub struct Rules {
    pub start_percent: f64,
    pub stop_percent: f64,
    pub min_age: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub struct TorrentRef {
    pub hash: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct Deletion {
    #[serde(flatten)]
    pub media: Media,
    /// torrents removidos junto, com os dados
    pub torrents: Vec<TorrentRef>,
    /// bytes que voltam a ficar livres por causa deste item
    pub frees: u64,
    /// apagado pela regra de "já visto" (não só por ser antigo)
    pub watched: bool,
}

#[derive(Debug, Serialize)]
pub struct Skip {
    pub title: String,
    pub reason: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Plan {
    pub used_percent: f64,
    /// bytes a liberar para chegar em `stop_percent` (0 se não precisa)
    pub need: u64,
    pub deletions: Vec<Deletion>,
    pub skipped: Vec<Skip>,
    pub freed: u64,
    pub projected_percent: f64,
    /// true se nem apagando tudo o que é permitido dá para chegar na meta
    pub short: bool,
}

pub fn plan(usage: Usage, library: Vec<Media>, torrents: &[Torrent], watching: &Watching, rules: Rules, now: DateTime<Utc>) -> Plan {
    plan_with_room(usage, library, torrents, watching, rules, now, 0)
}

/// Quantos episódios, nas pontas da temporada, precisam estar vistos para ela
/// contar como "vista": 1 até 4 episódios, 2 até 8, 3 daí em diante.
fn required_edges(episodes: usize) -> usize {
    match episodes {
        0 => 0,
        1..=4 => 1,
        5..=8 => 2,
        _ => 3,
    }
}

/// Arquivos que contam como "já vistos até o fim": filme visto, ou todos os
/// arquivos de uma temporada com 75 % vistos incluindo as duas pontas.
fn watched_files(library: &[Media], played: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    let mut watched: HashSet<PathBuf> = HashSet::new();
    let mut seasons: HashMap<(i64, i64), Vec<(i64, &Media)>> = HashMap::new();
    for m in library {
        match (&m.media, m.slot) {
            (MediaRef::Movie { .. }, _) if played.contains(&m.path) => {
                watched.insert(m.path.clone());
            }
            (MediaRef::Episode { series_id, .. }, Some((season, episode))) => {
                seasons.entry((*series_id, season)).or_default().push((episode, m));
            }
            _ => {}
        }
    }
    for mut files in seasons.into_values() {
        files.sort_by_key(|(episode, _)| *episode);
        let seen: Vec<bool> = files.iter().map(|(_, m)| played.contains(&m.path)).collect();
        let edges = required_edges(files.len());
        let ends_seen = seen[..edges].iter().chain(&seen[seen.len() - edges..]).all(|&v| v);
        let enough = 4 * seen.iter().filter(|&&v| v).count() >= 3 * files.len();
        if ends_seen && enough {
            watched.extend(files.iter().map(|(_, m)| m.path.clone()));
        }
    }
    watched
}

/// Como `plan`, mas libera `extra` bytes além da meta de `stop_percent` (e age
/// mesmo abaixo de `start_percent`): é o pedido de espaço do vault-sync para
/// um jogo novo.
pub fn plan_with_room(usage: Usage, mut library: Vec<Media>, torrents: &[Torrent], watching: &Watching, rules: Rules, now: DateTime<Utc>, extra: u64) -> Plan {
    let used = usage.used_percent();
    let target_avail = (usage.total as f64 * (1.0 - rules.stop_percent / 100.0)).ceil() as u64 + extra;
    let need = if used > rules.start_percent || extra > 0 { target_avail.saturating_sub(usage.avail) } else { 0 };

    let mut out = Plan { used_percent: used, need, deletions: vec![], skipped: vec![], freed: 0, projected_percent: used, short: false };
    if need == 0 {
        return out;
    }

    // de qual torrent cada inode faz parte
    let mut by_inode: HashMap<Inode, Vec<usize>> = HashMap::new();
    for (i, t) in torrents.iter().enumerate() {
        for f in &t.files {
            by_inode.entry(f.inode).or_default().push(i);
        }
    }
    // séries/filmes com algo em andamento: protegidos por inteiro
    let protected: BTreeSet<Group> = library.iter().filter(|m| watching.paths.contains(&m.path)).map(|m| m.media.group()).collect();

    let watched = watched_files(&library, &watching.played);
    library.sort_by_key(|m| (!watched.contains(&m.path), m.added));
    let mut removed_torrents: HashSet<usize> = HashSet::new();
    // nomes já apagados por inode (biblioteca + arquivos de torrent removidos)
    let mut gone: HashMap<Inode, u64> = HashMap::new();

    for m in library {
        if out.freed >= need {
            break;
        }
        if protected.contains(&m.media.group()) {
            out.skipped.push(Skip { title: m.title, reason: "sendo assistido" });
            continue;
        }
        if now - m.added < rules.min_age {
            out.skipped.push(Skip { title: m.title, reason: "recente" });
            continue;
        }

        // torrents que contêm este dado: saem junto
        let ts: Vec<usize> = by_inode.get(&m.inode).cloned().unwrap_or_default();
        let new_ts: Vec<usize> = ts.iter().copied().filter(|t| !removed_torrents.contains(t)).collect();

        // quantos nomes deste dado somem: o da biblioteca + os dos torrents
        let links_gone = 1 + ts.iter().map(|&t| torrents[t].files.iter().filter(|f| f.inode == m.inode).count() as u64).sum::<u64>();
        if links_gone < m.nlink {
            // outro nome fora do Sonarr/Radarr/qBittorrent: apagar não libera nada
            out.skipped.push(Skip { title: m.title, reason: "outra cópia fora do controle do Anubis" });
            continue;
        }

        let mut frees = m.size;
        *gone.entry(m.inode).or_default() += links_gone;
        // arquivos só do torrent (sem nome na biblioteca) também saem
        for &t in &new_ts {
            for f in &torrents[t].files {
                if f.inode == m.inode {
                    continue;
                }
                let g = gone.entry(f.inode).or_default();
                *g += 1;
                if *g == f.nlink {
                    frees += f.size;
                }
            }
            removed_torrents.insert(t);
        }

        out.freed += frees;
        out.deletions.push(Deletion {
            torrents: new_ts.iter().map(|&t| TorrentRef { hash: torrents[t].hash.clone(), name: torrents[t].name.clone() }).collect(),
            watched: watched.contains(&m.path),
            media: m,
            frees,
        });
    }

    out.short = out.freed < need;
    out.projected_percent = Usage { total: usage.total, avail: usage.avail + out.freed }.used_percent();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn rules() -> Rules {
        Rules { start_percent: 85.0, stop_percent: 75.0, min_age: Duration::days(7) }
    }
    fn now() -> DateTime<Utc> {
        "2026-09-27T12:00:00Z".parse().unwrap()
    }
    fn days_ago(d: i64) -> DateTime<Utc> {
        now() - Duration::days(d)
    }
    fn movie(id: i64, days: i64, size_gb: u64, nlink: u64) -> Media {
        Media {
            media: MediaRef::Movie { file_id: id, movie_id: id },
            title: format!("filme {id}"),
            path: format!("/lib/m{id}.mkv").into(),
            size: size_gb * GB,
            added: days_ago(days),
            inode: (1, id as u64),
            nlink,
            slot: None,
        }
    }
    fn episode(file: i64, series: i64, days: i64, size_gb: u64) -> Media {
        Media {
            media: MediaRef::Episode { file_id: file, series_id: series, episode_ids: vec![file] },
            title: format!("s{series} e{file}"),
            path: format!("/lib/s{series}/e{file}.mkv").into(),
            size: size_gb * GB,
            added: days_ago(days),
            inode: (1, 1000 + file as u64),
            nlink: 1,
            slot: Some((1, file)),
        }
    }
    /// disco de 100 GB com `used` GB ocupados
    fn disk(used: u64) -> Usage {
        Usage { total: 100 * GB, avail: (100 - used) * GB }
    }

    #[test]
    fn below_start_does_nothing() {
        let p = plan(disk(85), vec![movie(1, 90, 10, 1)], &[], &Watching::default(), rules(), now());
        assert_eq!(p.need, 0);
        assert!(p.deletions.is_empty());
    }

    #[test]
    fn deletes_oldest_first_until_stop_percent() {
        // 90% usado → precisa liberar 15 GB para chegar a 75%
        let lib = vec![movie(1, 10, 10, 1), movie(2, 300, 10, 1), movie(3, 100, 10, 1)];
        let p = plan(disk(90), lib, &[], &Watching::default(), rules(), now());
        assert!(p.need.abs_diff(15 * GB) <= 1, "{}", p.need); // ceil() do float pode somar 1 byte
        let order: Vec<_> = p.deletions.iter().map(|d| d.media.title.as_str()).collect();
        assert_eq!(order, ["filme 2", "filme 3"]); // 300 e 100 dias; o de 10 dias fica
        assert_eq!(p.freed, 20 * GB);
        assert!(!p.short);
        assert!(p.projected_percent <= 75.0);
    }

    #[test]
    fn skips_recent_items() {
        let p = plan(disk(90), vec![movie(1, 3, 20, 1)], &[], &Watching::default(), rules(), now());
        assert!(p.deletions.is_empty());
        assert_eq!(p.skipped[0].reason, "recente");
        assert!(p.short);
    }

    #[test]
    fn protects_the_whole_series_being_watched() {
        // e1 (antigo) e e2 da série 7; alguém está no meio do e2 → a série inteira fica
        let lib = vec![episode(1, 7, 200, 10), episode(2, 7, 200, 10), movie(9, 50, 20, 1)];
        let watching = Watching { paths: [PathBuf::from("/lib/s7/e2.mkv")].into(), ..Default::default() };
        let p = plan(disk(90), lib, &[], &watching, rules(), now());
        let titles: Vec<_> = p.deletions.iter().map(|d| d.media.title.as_str()).collect();
        assert_eq!(titles, ["filme 9"]);
        assert_eq!(p.skipped.iter().filter(|s| s.reason == "sendo assistido").count(), 2);
    }

    #[test]
    fn removes_the_seeding_torrent_so_space_is_really_freed() {
        // o filme tem 2 nomes: biblioteca + arquivo do torrent (hardlink)
        let lib = vec![movie(1, 90, 20, 2)];
        let t = Torrent { hash: "abc".into(), name: "Filme.1".into(), files: vec![TorrentFile { inode: (1, 1), size: 20 * GB, nlink: 2 }] };
        let p = plan(disk(90), lib, &[t], &Watching::default(), rules(), now());
        assert_eq!(p.deletions[0].torrents[0].hash, "abc");
        assert_eq!(p.freed, 20 * GB);
    }

    #[test]
    fn counts_torrent_only_files_and_removes_a_pack_once() {
        // pacote com e1, e2 (na biblioteca) e um extra que só existe no torrent
        let mut e1 = episode(1, 5, 120, 10);
        let mut e2 = episode(2, 5, 110, 10);
        e1.nlink = 2;
        e2.nlink = 2;
        let pack = Torrent {
            hash: "pack".into(),
            name: "Serie.S01".into(),
            files: vec![
                TorrentFile { inode: e1.inode, size: 10 * GB, nlink: 2 },
                TorrentFile { inode: e2.inode, size: 10 * GB, nlink: 2 },
                TorrentFile { inode: (1, 5555), size: 2 * GB, nlink: 1 },
            ],
        };
        let p = plan(disk(99), vec![e1, e2], &[pack], &Watching::default(), rules(), now());
        // e1 sai com o pacote: libera e1 + o extra; e2 perde o nome do torrent
        // junto (pacote já removido), e libera ao sair da biblioteca
        assert_eq!(p.deletions[0].torrents[0].name, "Serie.S01");
        assert_eq!(p.deletions[0].frees, 12 * GB);
        assert!(p.deletions[1].torrents.is_empty());
        assert_eq!(p.deletions[1].frees, 10 * GB);
        assert_eq!(p.freed, 22 * GB);
    }

    #[test]
    fn skips_data_with_names_outside_anubis_control() {
        // 3 nomes, mas só a biblioteca e 1 torrent são conhecidos: sobraria 1
        let lib = vec![movie(1, 90, 20, 3)];
        let t = Torrent { hash: "abc".into(), name: "F".into(), files: vec![TorrentFile { inode: (1, 1), size: 20 * GB, nlink: 3 }] };
        let p = plan(disk(90), lib, &[t], &Watching::default(), rules(), now());
        assert!(p.deletions.is_empty());
        assert_eq!(p.skipped[0].reason, "outra cópia fora do controle do Anubis");
    }

    fn played(paths: &[&str]) -> Watching {
        Watching { played: paths.iter().map(PathBuf::from).collect(), ..Default::default() }
    }

    #[test]
    fn watched_movie_goes_before_an_older_unwatched_one() {
        // o filme 1 é o mais antigo, mas o 2 já foi visto: sai primeiro
        let lib = vec![movie(1, 300, 10, 1), movie(2, 100, 10, 1)];
        let p = plan(disk(90), lib, &[], &played(&["/lib/m2.mkv"]), rules(), now());
        let order: Vec<_> = p.deletions.iter().map(|d| (d.media.title.as_str(), d.watched)).collect();
        assert_eq!(order, [("filme 2", true), ("filme 1", false)]);
    }

    /// temporada de `n` episódios (série 4), de 200 dias atrás
    fn season(n: i64) -> Vec<Media> {
        (1..=n).map(|e| episode(e, 4, 200, 1)).collect()
    }
    fn seen(eps: &[i64]) -> Watching {
        played(&eps.iter().map(|e| format!("/lib/s4/e{e}.mkv")).collect::<Vec<_>>().iter().map(String::as_str).collect::<Vec<_>>())
    }

    #[test]
    fn season_with_75_percent_and_both_ends_seen_counts_as_watched() {
        let lib: Vec<Media> = season(12).into_iter().chain([movie(9, 400, 1, 1)]).collect();
        // 9 de 12 = 75 %, com e1-e3 e e10-e12 vistos
        let w = seen(&[1, 2, 3, 4, 5, 10, 11, 12, 9]);
        let p = plan(disk(90), lib, &[], &w, rules(), now());
        // o filme (mais antigo, mas não visto) fica por último; a temporada inteira vem antes
        assert!(p.deletions[..12].iter().all(|d| d.watched));
        assert_eq!(p.deletions.last().map(|d| d.media.title.as_str()), Some("filme 9"));
    }

    #[test]
    fn season_missing_an_edge_or_below_75_percent_falls_back_to_oldest_first() {
        // 9 de 12 vistos, mas faltam e11 e e12 (ponta final) → não conta como vista
        let w = seen(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let p = plan(disk(99), season(12), &[], &w, rules(), now());
        assert!(p.deletions.iter().all(|d| !d.watched));
        // pontas vistas, mas só 6 de 12 (50 %)
        let w = seen(&[1, 2, 3, 10, 11, 12]);
        let p = plan(disk(99), season(12), &[], &w, rules(), now());
        assert!(p.deletions.iter().all(|d| !d.watched));
    }

    #[test]
    fn short_seasons_need_only_proportional_edges() {
        assert_eq!([0, 1, 4, 5, 8, 9, 24].map(required_edges), [0, 1, 1, 2, 2, 3, 3]);
        // 4 episódios, 3 vistos (75 %), pontas e1 e e4 vistas
        let w = seen(&[1, 3, 4]);
        let p = plan(disk(99), season(4), &[], &w, rules(), now());
        assert!(p.deletions.iter().all(|d| d.watched));
    }

    #[test]
    fn room_request_frees_extra_bytes_even_below_start_percent() {
        // 50 % usado: sem pedido, nada a fazer
        let r = Rules { start_percent: 85.0, stop_percent: 85.0, min_age: Duration::days(7) };
        let lib = vec![movie(1, 90, 30, 1), movie(2, 80, 30, 1)];
        let none = plan_with_room(disk(50), lib.clone(), &[], &Watching::default(), r, now(), 0);
        assert_eq!(none.need, 0);
        // 80 % usado (20 GB livres) + jogo de 20 GB: a meta é 15 GB livres depois do jogo,
        // então precisa de 35 GB livres agora → liberar 15 GB; um filme de 30 GB basta
        let p = plan_with_room(disk(80), lib, &[], &Watching::default(), r, now(), 20 * GB);
        assert!(p.need.abs_diff(15 * GB) <= 1, "{}", p.need); // ceil() do float pode somar 1 byte
        assert_eq!(p.deletions.len(), 1);
        assert!(!p.short);
    }
}

//! Dublagem avulsa: quais versões dubladas valem a pena e em que ordem. Só o
//! áudio interessa (a imagem vem do vídeo da biblioteca), então a régua é o
//! som que o nome da versão anuncia:
//! - piso: fora as de áudio ruim (gravação na sala de cinema, microfone,
//!   "LQ", mono, MP3, bitrate de áudio muito baixo quando o nome diz);
//! - ordem: canais primeiro (5.1 antes de estéreo — a mesma régua do
//!   `dubcache.rs`), depois Atmos, depois o codec (sem perda > DDP/E-AC3 >
//!   DD/AC3/DTS > AAC/Opus > não informado); depois as com fontes e, por
//!   último, a menor. Sem teto de tamanho: a melhor dublagem vale o download.

use crate::stream::Candidate;
use std::cmp::Reverse;

/// bitrate de áudio abaixo disto (quando o nome informa) é ruim
const MIN_KBPS: u32 = 96;
/// qualidades do Radarr/Sonarr cujo áudio vem do ambiente da sala
const BAD_QUALITIES: [&str; 6] = ["CAM", "TELESYNC", "TELECINE", "WORKPRINT", "DVDSCR", "REGIONAL"];
/// palavras do nome que denunciam áudio ruim (sala de cinema, microfone, baixa qualidade, MP3)
const BAD_WORDS: [&str; 15] = ["CAM", "CAMRIP", "HDCAM", "TS", "HDTS", "TELESYNC", "TC", "HDTC", "TELECINE", "WORKPRINT", "DVDSCR", "LQ", "MIC", "MP3", "MONO"];
/// layouts de canais escritos no nome ("DDP5.1", "DUAL 5.1", "AAC2.0")
const LAYOUTS: [(&str, u32); 4] = [("7.1", 8), ("5.1", 6), ("2.0", 2), ("1.0", 1)];
/// codec pelo começo da palavra (a primeira que casa vale: DTSHD antes de DTS)
const CODECS: [(&str, u8); 10] = [
    ("TRUEHD", 5),
    ("FLAC", 5),
    ("LPCM", 5),
    ("DTSHD", 5),
    ("DDP", 4),
    ("EAC3", 4),
    ("AC3", 3),
    ("DTS", 3),
    ("AAC", 2),
    ("OPUS", 2),
];
/// codec escrito com separador, que a divisão em palavras quebraria
const CODECS_RAW: [(&str, u8); 5] = [("DD+", 4), ("E-AC3", 4), ("E-AC-3", 4), ("DTS-HD", 5), ("DTS-X", 5)];

/// Qualidade do áudio anunciada no nome; a ordem dos campos decide o `Ord`
/// (canais pesam mais que Atmos, que pesa mais que o codec).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AudioRank {
    /// 0 = o nome não diz
    channels: u32,
    atmos: bool,
    /// 1 = o nome não diz
    codec: u8,
}

fn words(t: &str) -> impl Iterator<Item = &str> {
    t.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty())
}

/// "DD", "DD5": Dolby Digital (sem confundir com DDP)
fn is_dd(w: &str) -> bool {
    w.strip_prefix("DD").is_some_and(|rest| rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_digit()))
}

fn word_codec(w: &str) -> Option<u8> {
    CODECS.iter().find(|(p, _)| w.starts_with(p)).map(|(_, r)| *r).or_else(|| is_dd(w).then_some(3))
}

/// Melhor codec citado no nome (já em maiúsculas).
fn codec(t: &str) -> u8 {
    let raw = CODECS_RAW.iter().filter(|(k, _)| t.contains(k)).map(|(_, r)| *r);
    raw.chain(words(t).filter_map(word_codec)).max().unwrap_or(1)
}

/// `pat` aparece em `t` como layout, sem dígito colado dos lados ("H.264"
/// não é "2.0"); a forma com espaço ("DDP5 1") só colada num codec.
fn has_layout(t: &str, pat: &str, glued: bool) -> bool {
    t.match_indices(pat).any(|(i, _)| {
        let before = t[..i].chars().next_back();
        let after = t[i + pat.len()..].chars().next();
        let free = !before.is_some_and(|c| c.is_ascii_digit() || c == '.') && !after.is_some_and(|c| c.is_ascii_digit());
        free && (!glued || before.is_some_and(|c| c.is_ascii_alphabetic()))
    })
}

/// Maior número de canais citado no nome (já em maiúsculas); 0 se não diz.
fn channels(t: &str) -> u32 {
    let layout = LAYOUTS.iter().filter(|(p, _)| has_layout(t, p, false) || has_layout(t, &p.replace('.', " "), true)).map(|(_, ch)| *ch);
    let named = words(t).filter_map(|w| match w {
        "STEREO" => Some(2),
        "MONO" => Some(1),
        _ => None,
    });
    layout.chain(named).max().unwrap_or(0)
}

/// Bitrates em kbps citados no nome ("AAC 64kbps", "128 Kbps").
fn kbps(t: &str) -> impl Iterator<Item = u32> + '_ {
    t.match_indices("KBPS").filter_map(|(i, _)| {
        let digits: String = t[..i].trim_end().chars().rev().take_while(char::is_ascii_digit).collect();
        digits.chars().rev().collect::<String>().parse().ok()
    })
}

/// Qualidade do áudio que o nome da versão anuncia.
pub(crate) fn audio_rank(title: &str) -> AudioRank {
    let t = title.to_uppercase();
    AudioRank { channels: channels(&t), atmos: t.contains("ATMOS"), codec: codec(&t) }
}

/// Piso de qualidade: áudio ruim pela qualidade que o Radarr/Sonarr leram
/// ou pelo próprio nome (palavras de gravação/baixa qualidade, mono,
/// bitrate de áudio abaixo de `MIN_KBPS`).
pub(crate) fn bad_audio(quality: &str, title: &str) -> bool {
    let (q, t) = (quality.to_uppercase(), title.to_uppercase());
    BAD_QUALITIES.iter().any(|k| q.contains(k)) || words(&t).any(|w| BAD_WORDS.contains(&w)) || channels(&t) == 1 || kbps(&t).any(|k| k < MIN_KBPS)
}

/// Melhor áudio primeiro; empate: com fontes antes de zero, depois a menor
/// (tamanho desconhecido por último).
pub(crate) fn sort_dubs(list: &mut [Candidate]) {
    list.sort_by_cached_key(|c| (Reverse(audio_rank(&c.title)), c.seeders == 0, c.size == 0, c.size));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn cand(title: &str, seeders: i64, size: u64) -> Candidate {
        Candidate {
            guid: title.into(),
            title: title.into(),
            size,
            seeders,
            rejected: false,
            reasons: vec![],
            playable: 2,
            pack: false,
            languages: vec!["Portuguese (Brazil)".into()],
            quality: "WEBDL-1080p".into(),
            raw: Value::Null,
        }
    }

    // títulos reais dos logs (Lazarus) e variações
    const TOONSHUB: &str = "[ToonsHub] Lazarus S01E13 1080p AMZN WEB-DL DDP2.0 H.264 (Multi-Audio, Multi-Subs)";
    const VARYG: &str = "Lazarus S01E13 The World Is Yours 1080p AMZN WEB-DL MULTi DDP2.0 H 264-VARYG (Multi-Audio, Multi-Subs)";
    const OPUS: &str = "[WEB-Rip AV1] [Opus] Lazarus S01 AMZN [1080p] [Multi-Audio] [Multi-Subs]";
    const ATMOS: &str = "Lazarus S01E13 1080p AMZN WEB-DL DUAL DDP5.1 Atmos H.264";
    const DDP51: &str = "Lazarus.S01E13.1080p.WEB-DL.DUAL.DDP5.1.H.264";
    const DDP51_SPACE: &str = "Lazarus S01E13 1080p NF WEB-DL DDP5 1 H 264-HHWEB";
    const DD51: &str = "Lazarus S01E13 1080p BluRay DUAL DD5.1 x264";
    const AAC20: &str = "Lazarus S01E13 1080p WEB-DL DUAL AAC2.0 x264";
    const DUAL51: &str = "Lazarus S01E13 WEB-DL 1080p DUAL 5.1";
    const SMALL: &str = "Lazarus S01E13 720p WEB-DL DUAL DDP2.0 x264";

    #[test]
    fn reads_channels_and_codec_from_real_titles() {
        let r = |c, a, k| AudioRank { channels: c, atmos: a, codec: k };
        assert_eq!(audio_rank(TOONSHUB), r(2, false, 4));
        assert_eq!(audio_rank(VARYG), r(2, false, 4));
        assert_eq!(audio_rank(OPUS), r(0, false, 2));
        assert_eq!(audio_rank(ATMOS), r(6, true, 4));
        assert_eq!(audio_rank(DDP51), r(6, false, 4));
        assert_eq!(audio_rank(DDP51_SPACE), r(6, false, 4));
        assert_eq!(audio_rank(DD51), r(6, false, 3));
        assert_eq!(audio_rank(AAC20), r(2, false, 2));
        assert_eq!(audio_rank(DUAL51), r(6, false, 1));
    }

    #[test]
    fn floor_drops_bad_audio() {
        for ok in [TOONSHUB, VARYG, OPUS, ATMOS, DDP51, DD51, AAC20, DUAL51, "Lazarus S01E13 720p HDTV x264 DUAL AAC 128kbps"] {
            assert!(!bad_audio("WEBDL-1080p", ok), "{ok}");
        }
        for bad in [
            "Lazarus S01E13 1080p WEB-DL DUAL MP3 x264",
            "Lazarus 2026 HDCAM DUBLADO",
            "Lazarus 2026 CAM x264",
            "Lazarus 2026 720p HDTS Dublado",
            "Lazarus 2026 TS Dublado",
            "Lazarus S01E13 DUBLADO MIC 720p",
            "Lazarus S01E13 720p LQ Dublado",
            "Lazarus S01E13 720p WEB-DL AAC1.0",
            "Lazarus S01E13 480p Mono",
            "Lazarus S01E13 720p AAC 64kbps",
        ] {
            assert!(bad_audio("WEBDL-720p", bad), "{bad}");
        }
        // pela qualidade que o Radarr leu, mesmo sem a palavra no nome
        assert!(bad_audio("TELESYNC", "Lazarus 2026 Dublado"));
    }

    #[test]
    fn best_audio_first_then_health_then_smaller() {
        let mut list = vec![
            cand(OPUS, 9, 300),
            cand(AAC20, 9, 200),
            cand(VARYG, 0, 100),
            cand(TOONSHUB, 4, 1500),
            cand(DD51, 9, 8000),
            cand(DUAL51, 9, 900),
            cand(DDP51, 0, 2000),
            cand(ATMOS, 0, 9000),
            cand(DDP51_SPACE, 3, 2500),
            cand(SMALL, 7, 900),
        ];
        sort_dubs(&mut list);
        let titles: Vec<&str> = list.iter().map(|c| c.title.as_str()).collect();
        // 5.1 (Atmos > DDP > DD > não informado) > 2.0 (DDP > AAC) > canais não informados;
        // no mesmo áudio, com fontes antes de zero (DDP 5.1; DDP 2.0) e, entre as
        // com fontes, a menor antes (DDP 2.0: 900 antes de 1500)
        assert_eq!(titles, [ATMOS, DDP51_SPACE, DDP51, DD51, DUAL51, SMALL, TOONSHUB, VARYG, AAC20, OPUS]);
    }
}

//! Detector de saltos de sincronia: dublagem e vídeo de cortes diferentes.
//!
//! Quando os três pontos do `check_sync` (`mux.rs`) discordam, a diferença
//! costuma ser um degrau: um trecho a mais numa das versões (Lazarus S01E13:
//! 3,01 s até o min ~8 e 3,68 s depois). Mesmo quando concordam, dois saltos
//! opostos entre eles se cancelam. Modelo: o atraso é constante por trecho
//! (a velocidade, a reta, já foi resolvida antes). Tudo em memória, sobre os
//! ataques e a energia a cada 10 ms das faixas já decodificadas, no tempo do
//! vídeo (a dublagem já esticada pela velocidade):
//! 1. Âncoras: os pontos do caminho rápido e as pontas (5 % e 95 %).
//! 2. `search(a, b)` entre âncoras vizinhas: se concordam e estão a até
//!    `COVER` s, não há salto; senão mede o meio e recursa nas duas metades,
//!    até o intervalo ter o tamanho de uma janela. Cada medida: janela de
//!    20 s no ponto, 40 s se sai pouco nítida e, ainda assim, desliza para os
//!    picos de atividade em volta; vale uma janela muito nítida sozinha ou
//!    duas que concordam (um valor isolado e fraco não é salto). Medidas
//!    memorizadas, orçamento que cresce com os saltos achados, com teto.
//!    Uma discordância só vira salto com os dois lados confiáveis (janela
//!    forte e o mesmo atraso em duas independentes, remedido se preciso);
//!    lado fraco sai das âncoras e o trecho herda o vizinho (lacuna).
//! 3. Com o intervalo do tamanho de uma janela, o quadro do salto sai da
//!    concordância quadro a quadro com um atraso antes e o outro depois.
//!    Se o vão entre os segundos que confirmam cada atraso é todo calado
//!    na PT da dublagem (e sem ataque no vídeo), o quadro exato não importa:
//!    corta no meio do vão.
//! 4. Corte no ponto mais quieto da faixa PT da dublagem a ±1 s dele; sem
//!    ponto quieto, recusa (cortaria fala).
//! 5. Conferência em laço fechado: mede pontos novos (os mais ativos); um
//!    resíduo > 0,1 s vira âncora e reabre só aquele intervalo. Por fim, os
//!    trechos explicam todas as janelas medidas (≤ 0,1 s).
//!
//! Convenção dos atrasos (como no `join`): t_dublagem = t_vídeo + atraso;
//! salto positivo = a dublagem tem conteúdo a mais (corta), negativo = o
//! vídeo tem cena a mais (entra silêncio).

use crate::mux::{FPS, TOLERANCE, locate};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::HashMap;

/// janela de uma medida, e a maior quando o pico sai pouco nítido (s)
const WINDOW: f64 = 20.0;
const WIDE_WINDOW: f64 = 40.0;
/// busca local em volta do atraso esperado (s): cobre um salto máximo
const MARGIN: f64 = 12.0;
/// nitidez mínima de uma janela de 20-40 s com busca local de ±12 s.
/// Calibrada no Lazarus S01E02 (PT × japonês, 131 janelas): as certas têm
/// mediana 11,7 (20 s) e 15,4 (40 s), mas 10 % ficam abaixo de ~4,4; as
/// deslocadas (pico fora da busca) têm p95 4,9 e máximo 6,0; as que erram o
/// atraso, no máximo 5,8 (20 s) e 5,3 (40 s). Um limiar baixo, junto da exigência de duas
/// janelas concordando em 0,1 s (`consensus`), aproveita mais janelas sem
/// aceitar ruído (duas erradas concordarem por acaso: ~1 % de cada vez).
pub(crate) const MIN_SCAN_SHARPNESS: f32 = 5.0;
/// acima desta nitidez uma janela vale sozinha (as erradas do Lazarus
/// S01E02 não passam de 6,0; folga de 2)
const SURE_SHARPNESS: f32 = 8.0;
const MAX_JUMPS: usize = 3;
const MAX_JUMP: f64 = 10.0;
/// Cobertura: nenhuma lacuna sem medida maior que isto (s). Dois saltos
/// opostos só passam se ficarem mais perto um do outro que isto e nenhuma
/// medida cair entre eles.
const COVER: f64 = 240.0;
/// Orçamento de janelas medidas: base + 2 por lacuna de cobertura + mais
/// por salto achado, nunca acima do teto.
const BUDGET: usize = 30;
const BUDGET_PER_JUMP: usize = 20;
const MAX_BUDGET: usize = 120;
/// lugares tentados por medida: o ponto e os picos de atividade em volta
const SPOTS: usize = 5;
/// pontas conferidas além dos pontos do caminho rápido (fração da duração)
const EDGES: [f64; 2] = [0.05, 0.95];
/// pontos novos da conferência em laço fechado, e rodadas no máximo
const VERIFY_POINTS: usize = 6;
const VERIFY_ROUNDS: usize = 3;
/// intervalo (s) em que, sem medida confiável no meio, o salto ainda é
/// procurado quadro a quadro (a concordância quadro a quadro não precisa de
/// pico nítido)
const PIN_LIMIT: f64 = 180.0;
/// raio da busca do ponto de corte em volta do salto (s)
const CUT_RADIUS: f64 = 1.0;
/// Localização do salto: segundos de concordância (1 s cada) que confirmam
/// cada atraso, procurados até `UNCERTAIN_SCAN` s de cada lado; o salto só
/// vale se o vão entre os confirmados não passa de `MAX_UNCERTAIN` s.
/// Calibrado no Lazarus S01E02: nos saltos certos (cortes em 6:23,6, 10:30 e
/// 11:06,6) os segundos vizinhos dão 3,8-16; em diálogo sem música ou
/// efeitos (7:42,6) nenhum segundo passa de 2,1 por 10 s, e o ruído chega a
/// 3,3 — daí 3,5. No salto negativo de 11:06,6 o último segundo antes dá
/// 6,6, e o primeiro confirmado depois vem 4 s adiante — daí 4 s.
const MIN_WINDOW_Z: f32 = 3.5;
const UNCERTAIN_SCAN: usize = 10;
const MAX_UNCERTAIN: f64 = 4.0;
/// quadros (10 ms) de cada lado da emenda que precisam estar quietos
const CUT_GUARD: isize = 3;
/// ponto quieto: energia PT abaixo deste percentil da faixa inteira
/// (calibrado no Lazarus S01E02, energia = ln da potência a cada 10 ms: as
/// pausas a ±1 s de 7:42,6 e 11:58 ficam em 8,2 e 6,5, abaixo do p5 =
/// 8,8; a ±1 s de 15:00, fala contínua, o melhor é 11,2 (entre p15 = 10,7 e
/// p25 = 11,7) e a ±1 s de 10:30, música e fala, 13,8. Com ruído rosa a
/// −50 dBFS por cima (casos de teste) o chão sobe para ~9,5 = p10, então
/// p10 rente ao chão recusaria pausas de verdade: p15)
const QUIET_PERCENTILE: f64 = 0.15;
/// ataque forte (desvios-padrão) para contar a atividade de uma janela
const BUSY_ONSET: f32 = 2.0;

/// Um trecho da junção: do segundo `start_video_s` do vídeo em diante, a
/// dublagem está `offset_s` s adiantada no arquivo dela (mesma convenção de
/// `SyncReport.offset`, em segundos da dublagem).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Segment {
    pub start_video_s: f64,
    pub offset_s: f64,
}

/// Uma janela medida: centro no vídeo (s), atraso (s, tempo do vídeo),
/// nitidez do pico e largura (s).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Probe {
    pub at: f64,
    pub offset: f64,
    pub sharpness: f32,
    pub len: f64,
}

/// Do segundo `at` do vídeo em diante, o atraso passa de `from` para `to`
/// (afinados ao quadro). `cut`: corte já escolhido (meio de um vão calado).
#[derive(Debug, Clone, Copy)]
struct Jump {
    at: f64,
    from: f64,
    to: f64,
    cut: Option<f64>,
}

/// Sinais no tempo do vídeo: ataques do vídeo e da dublagem (já na
/// velocidade) e energia da faixa PT da dublagem (onde cortar).
pub(crate) struct Signals<'a> {
    pub video: &'a [f32],
    pub dub: &'a [f32],
    pub pt: &'a [f32],
}

/// Minuto:segundo, para as mensagens.
fn clock(secs: f64) -> String {
    format!("{}:{:04.1}", (secs / 60.0) as u32, secs % 60.0)
}

fn frames(secs: f64) -> isize {
    (secs * FPS as f64).round() as isize
}

/// Mede o atraso de `len` s da dublagem a partir de `at + guess`,
/// procurando-os no vídeo a ±`search` s de `at`.
pub(crate) fn probe(video: &[f32], dub: &[f32], at: f64, len: f64, guess: f64, search: f64) -> Option<Probe> {
    let p0 = usize::try_from(frames(at + guess)).ok()?;
    let probe = dub.get(p0..p0 + frames(len) as usize)?;
    let r0 = frames(at - search).max(0) as usize;
    let r1 = (frames(at + len + search).max(0) as usize).min(video.len());
    let (lag, sharpness) = locate(video.get(r0..r1)?, probe)?;
    // onde o trecho da dublagem começa no vídeo
    let start = (r0 + lag) as f64 / FPS as f64;
    Some(Probe { at: start + len / 2.0, offset: p0 as f64 / FPS as f64 - start, sharpness, len })
}

/// As medidas que concordam com a mediana (ao menos duas): um valor
/// isolado não conta.
fn consensus(probes: &[Probe]) -> Option<Vec<Probe>> {
    let mut v: Vec<f64> = probes.iter().map(|p| p.offset).collect();
    v.sort_by(f64::total_cmp);
    let med = *v.get(v.len() / 2)?;
    let close: Vec<Probe> = probes.iter().filter(|p| (p.offset - med).abs() <= TOLERANCE).copied().collect();
    (close.len() >= 2).then_some(close)
}

/// O atraso (mediana) das medidas que concordam e onde elas estão no vídeo
/// (primeiro e último centro).
fn summary(close: &[Probe]) -> (f64, f64, f64) {
    let mut v: Vec<f64> = close.iter().map(|p| p.offset).collect();
    v.sort_by(f64::total_cmp);
    let at = |f: fn(f64, f64) -> f64, start| close.iter().map(|p| p.at).fold(start, f);
    (v[v.len() / 2], at(f64::min, f64::MAX), at(f64::max, f64::MIN))
}

/// Valor no percentil `q` (0-1).
pub(crate) fn percentile(values: &[f32], q: f64) -> f32 {
    let mut v = values.to_vec();
    if v.is_empty() {
        return 0.0;
    }
    let k = ((v.len() - 1) as f64 * q) as usize;
    *v.select_nth_unstable_by(k, f32::total_cmp).1
}

/// Vídeo × dublagem no quadro `k`, com a dublagem `shift` quadros adiante.
fn score(s: &Signals, k: usize, shift: isize) -> f32 {
    let d = usize::try_from(k as isize + shift).ok().and_then(|i| s.dub.get(i));
    s.video.get(k).zip(d).map_or(0.0, |(v, d)| v * d)
}

/// O atraso `o` (s) afinado em ±2 quadros nos quadros `k0..k1` (um quadro
/// errado já desfaz a concordância dos ataques).
fn refine(s: &Signals, k0: usize, k1: usize, o: f64) -> isize {
    let total = |shift: isize| (k0..k1).map(|k| score(s, k, shift)).sum::<f32>();
    (frames(o) - 2..=frames(o) + 2).max_by(|a, b| total(*a).total_cmp(&total(*b))).unwrap_or(frames(o))
}

/// Somas acumuladas da concordância com `shift` em `k0..k1`.
fn cumulative(s: &Signals, k0: usize, k1: usize, shift: isize) -> Vec<f32> {
    let acc = (k0..k1).map(|k| score(s, k, shift)).scan(0.0, |acc, x| {
        *acc += x;
        Some(*acc)
    });
    std::iter::once(0.0).chain(acc).collect()
}

/// O quadro do salto em `k0..k1`: maximiza a concordância do vídeo com o
/// atraso `from` antes e `to` depois. Num salto negativo o vídeo tem `gap`
/// quadros sem par na dublagem, que ficam de fora da conta.
fn changepoint(s: &Signals, k0: usize, k1: usize, from: isize, to: isize, gap: usize) -> Option<usize> {
    let n = k1.checked_sub(k0)?.checked_sub(gap)?;
    let (l, r) = (cumulative(s, k0, k1, from), cumulative(s, k0, k1, to));
    let total = r[k1 - k0];
    let fit = |j: usize| l[j] + total - r[j + gap];
    (0..=n).max_by(|&a, &b| fit(a).total_cmp(&fit(b))).map(|j| k0 + j)
}

/// Concordância de 1 s a partir do quadro `start` com `shift`, em desvios
/// do que dá a dublagem fora do lugar (deslocada 3-15 s).
fn window_z(s: &Signals, start: usize, shift: isize) -> f32 {
    let sum = |sh: isize| (start..start + FPS).map(|k| score(s, k, sh)).sum::<f32>();
    let null: Vec<f32> = (3..=15).flat_map(|x| [shift + x * 100 + 37, shift - x * 100 - 37]).map(sum).collect();
    let mean = null.iter().sum::<f32>() / null.len() as f32;
    let sd = (null.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / null.len() as f32).sqrt().max(1e-6);
    (sum(shift) - mean) / sd
}

/// O vão em volta do quadro `at` (quadros do vídeo): do fim do último
/// segundo antes dele que confirma `from` ao começo do primeiro depois
/// (passado o vídeo sem par) que confirma `to`, procurados até `scan` s.
/// Só falas em volta: nada confirma.
fn confirmed(s: &Signals, at: usize, gap: usize, (from, to): (isize, isize), scan: usize) -> Option<(usize, usize)> {
    let before = (1..=scan).find(|i| at.checked_sub(i * FPS).is_some_and(|k| window_z(s, k, from) >= MIN_WINDOW_Z))?;
    let after = (0..scan).find(|i| window_z(s, at + gap + i * FPS, to) >= MIN_WINDOW_Z)?;
    Some((at + FPS - before * FPS, at + gap + after * FPS))
}

/// Os atrasos (≥ 3 pontos confiáveis) formam uma reta inclinada: é
/// velocidade, não salto.
pub(crate) fn is_line(points: &[(f64, f64)]) -> bool {
    if points.len() < 3 {
        return false;
    }
    let n = points.len() as f64;
    let (mx, my) = (points.iter().map(|p| p.0).sum::<f64>() / n, points.iter().map(|p| p.1).sum::<f64>() / n);
    let var: f64 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
    let slope = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum::<f64>() / var.max(1e-9);
    let residual = points.iter().map(|p| (p.1 - my - slope * (p.0 - mx)).abs()).fold(0.0, f64::max);
    let span = points.iter().map(|p| p.0).fold(f64::MIN, f64::max) - points.iter().map(|p| p.0).fold(f64::MAX, f64::min);
    residual <= TOLERANCE && (slope * span).abs() > TOLERANCE
}

/// Medida memorizada: centro, janela, palpite e busca, em quadros.
type Key = (isize, isize, isize, isize);

struct Scan<'a> {
    s: &'a Signals<'a>,
    /// ataques fortes do vídeo acumulados: a atividade de uma janela em O(1)
    busy: Vec<u32>,
    /// limiar de ponto quieto da faixa PT (`QUIET_PERCENTILE`)
    quiet: f32,
    memo: HashMap<Key, Option<Probe>>,
    /// medidas confirmadas (para a conferência)
    probes: Vec<Probe>,
    /// âncoras e meios medidos pela busca, em ordem
    marks: Vec<Probe>,
    used: usize,
    base: usize,
    /// o orçamento acabou em alguma medida
    short: bool,
    /// lacunas de cobertura sem medida possível (aceitas)
    holes: usize,
    reopened: usize,
    jumps: Vec<Jump>,
}

/// O que o detector achou: trechos, janelas confirmadas e quantas mediu.
pub(crate) struct Found {
    pub segments: Vec<Segment>,
    pub probes: Vec<Probe>,
    pub measures: usize,
}

impl<'a> Scan<'a> {
    fn new(s: &'a Signals<'a>, duration: f64) -> Self {
        let busy = std::iter::once(0).chain(s.video.iter().scan(0u32, |acc, &x| {
            *acc += u32::from(x > BUSY_ONSET);
            Some(*acc)
        })).collect();
        let base = BUDGET + 2 * (duration / COVER).ceil() as usize;
        let quiet = percentile(s.pt, QUIET_PERCENTILE);
        Self { s, busy, quiet, memo: HashMap::new(), probes: vec![], marks: vec![], used: 0, base, short: false, holes: 0, reopened: 0, jumps: vec![] }
    }

    /// Janelas que ainda podem ser medidas: mais quando há saltos, com teto.
    fn budget(&self) -> usize {
        (self.base + BUDGET_PER_JUMP * self.jumps.len()).min(MAX_BUDGET)
    }

    fn activity(&self, center: f64, len: f64) -> u32 {
        let max = self.busy.len() - 1;
        let (a, b) = ((frames(center - len / 2.0).max(0) as usize).min(max), (frames(center + len / 2.0).max(0) as usize).min(max));
        self.busy[b] - self.busy[a]
    }

    /// Centros de janela em `lo..=hi`: os de mais ataques primeiro, a meia
    /// janela uns dos outros (conteúdos diferentes).
    fn candidates(&self, lo: f64, hi: f64, len: f64) -> Vec<f64> {
        let duration = self.s.video.len() as f64 / FPS as f64;
        let (from, to) = (lo.max(len / 2.0), hi.min(duration - len / 2.0));
        let mut all: Vec<f64> = (0..).map(|i| from + f64::from(i)).take_while(|c| *c <= to).collect();
        all.sort_by_key(|c| std::cmp::Reverse(self.activity(*c, len)));
        let mut chosen: Vec<f64> = vec![];
        for c in all {
            if chosen.len() < SPOTS && chosen.iter().all(|x| (x - c).abs() >= len / 2.0) {
                chosen.push(c);
            }
        }
        chosen
    }

    /// Onde medir perto de `t`: o próprio ponto, depois os picos de
    /// atividade de `lo..=hi` (o ponto sem sinal desliza para eles).
    fn spots(&self, t: f64, lo: f64, hi: f64) -> Vec<f64> {
        let t = t.clamp(lo, hi);
        let peaks = self.candidates(lo, hi, WINDOW).into_iter().filter(|c| (c - t).abs() >= WINDOW / 2.0);
        std::iter::once(t).chain(peaks).take(SPOTS).collect()
    }

    /// Uma janela (memorizada; a nova conta no orçamento): só as nítidas.
    fn probe(&mut self, center: f64, len: f64, guess: f64, search: f64) -> Option<Probe> {
        let key = (frames(center), frames(len), frames(guess), frames(search));
        if let Some(p) = self.memo.get(&key) {
            return *p;
        }
        if self.used >= self.budget() {
            self.short = true;
            return None;
        }
        self.used += 1;
        let p = probe(self.s.video, self.s.dub, center - len / 2.0, len, guess, search).filter(|p| p.sharpness >= MIN_SCAN_SHARPNESS);
        self.memo.insert(key, p);
        p
    }

    /// Janela adaptativa no centro `c`: 20 s; se não sai muito nítida, 40 s;
    /// fica a mais nítida das duas.
    fn adaptive(&mut self, c: f64, guess: f64, search: f64) -> Option<Probe> {
        let narrow = self.probe(c, WINDOW, guess, search);
        if narrow.is_some_and(|p| p.sharpness >= SURE_SHARPNESS) {
            return narrow;
        }
        let wide = self.probe(c, WIDE_WINDOW, guess, search);
        narrow.into_iter().chain(wide).max_by(|a, b| a.sharpness.total_cmp(&b.sharpness))
    }

    /// O atraso perto de `t` (centros em `lo..=hi`): uma janela muito nítida
    /// ou duas que concordam. Também onde ficam as que confirmaram (primeira
    /// e última).
    fn measure_at(&mut self, t: f64, lo: f64, hi: f64, guess: f64, search: f64) -> Option<(f64, f64, f64)> {
        let mut weak: Vec<Probe> = vec![];
        for c in self.spots(t, lo, hi) {
            let Some(p) = self.adaptive(c, guess, search) else { continue };
            let close = if p.sharpness >= SURE_SHARPNESS { Some(vec![p]) } else { consensus(&[weak.as_slice(), &[p]].concat()) };
            weak.push(p);
            if let Some(close) = close {
                self.probes.extend(&close);
                return Some(summary(&close));
            }
        }
        None
    }

    /// Guarda uma âncora/meio medido, em ordem.
    fn mark(&mut self, p: Probe) {
        let i = self.marks.partition_point(|m| m.at < p.at);
        self.marks.insert(i, p);
    }

    /// Pontos do caminho rápido confiáveis + as pontas, em ordem.
    fn anchors(&mut self, fast: &[Probe], duration: f64) {
        self.probes.extend(fast);
        fast.iter().for_each(|p| self.mark(*p));
        for m in EDGES.map(|f| duration * f) {
            let Some(near) = self.marks.iter().min_by(|a, b| (a.at - m).abs().total_cmp(&(b.at - m).abs())) else { break };
            let guess = near.offset;
            if let Some((offset, at, _)) = self.measure_at(m, m - WIDE_WINDOW, m + WIDE_WINDOW, guess, MARGIN) {
                self.mark(Probe { at, offset, sharpness: MIN_SCAN_SHARPNESS, len: WINDOW });
            }
        }
    }

    /// Busca entre duas medidas: concordam e perto (≤ `COVER`) = sem salto;
    /// senão mede o meio e recursa nas metades, até a janela (`pin`).
    fn search(&mut self, a: Probe, b: Probe) -> Result<()> {
        let (step, span) = (b.offset - a.offset, b.at - a.at);
        if step.abs() > MAX_JUMP {
            bail!("salto de {step:+.1} s perto do min {:.0} (máximo {MAX_JUMP:.0} s)", (a.at + b.at) / 120.0);
        }
        let agree = step.abs() <= TOLERANCE;
        if agree && span <= COVER {
            return Ok(());
        }
        // só vira salto com os dois lados confiáveis (remedidos se preciso)
        let weak = if agree { vec![] } else { self.weak_sides(a, b) };
        if !weak.is_empty() {
            return self.inherit(&weak);
        }
        if !agree && span <= WINDOW {
            return self.pin(a, b);
        }
        // o meio, na metade central do intervalo
        let q = span / 4.0;
        let measured = self.measure_at(a.at + span / 2.0, a.at + q, b.at - q, (a.offset + b.offset) / 2.0, step.abs() / 2.0 + MARGIN);
        let Some((offset, first, last)) = measured else { return self.unmeasured(a, b) };
        let mid = |at: f64| Probe { at: at.clamp(a.at, b.at), offset, sharpness: MIN_SCAN_SHARPNESS, len: WINDOW };
        let (m0, m1) = (mid(first), mid(last));
        self.mark(m0);
        self.mark(m1);
        // à esquerda da primeira janela que confirmou o meio, entre elas e à direita da última
        self.search(a, m0)?;
        self.search(m0, m1)?;
        self.search(m1, b)
    }

    /// Nada medido no meio de `a..b`: lacuna aceita se concordam; senão o
    /// quadro a quadro em intervalo curto, ou recusa com o motivo.
    fn unmeasured(&mut self, a: Probe, b: Probe) -> Result<()> {
        if (b.offset - a.offset).abs() <= TOLERANCE {
            self.holes += 1;
            return Ok(());
        }
        if b.at - a.at <= PIN_LIMIT {
            return self.pin(a, b);
        }
        let why = if self.short { format!(" (acabou o orçamento de {} medidas)", self.budget()) } else { String::new() };
        bail!("nenhuma medida confiável entre os min {:.1} e {:.1}{why}", a.at / 60.0, b.at / 60.0)
    }

    /// As janelas confirmadas com o atraso de `m`, contíguas a ele no vídeo
    /// (sem uma discordante no meio), uma por centro.
    fn support(&self, m: &Probe) -> Vec<Probe> {
        let mut v = self.probes.clone();
        v.sort_by(|x, y| x.at.total_cmp(&y.at));
        v.dedup_by(|x, y| frames(x.at) == frames(y.at) && (x.offset - y.offset).abs() <= TOLERANCE);
        let i = v.partition_point(|p| p.at < m.at);
        let same = |p: &&Probe| (p.offset - m.offset).abs() <= TOLERANCE;
        v[..i].iter().rev().take_while(same).chain(v[i..].iter().take_while(same)).copied().collect()
    }

    /// Lado confiável de uma discordância: nitidez forte e o mesmo atraso em
    /// duas janelas independentes (a longa do caminho rápido, 120 s, vale
    /// por várias). Na música de encerramento do Lazarus S01E13 (inglês ×
    /// inglês) duas janelas fracas (7,4 e 5,7) concordaram num atraso 0,18 s
    /// errado e viraram um salto falso.
    fn firm(&self, m: &Probe) -> bool {
        let run = self.support(m);
        run.iter().any(|p| p.sharpness >= SURE_SHARPNESS) && (run.len() >= 2 || run.iter().any(|p| p.len > 2.0 * WIDE_WINDOW))
    }

    /// Um lado não confiável é remedido com o atraso dele: os picos de
    /// atividade de `lo..=hi` e uma janela de 80 s no ponto; as que
    /// concordam entram nas confirmadas.
    fn confirm(&mut self, m: Probe, lo: f64, hi: f64) -> bool {
        if self.firm(&m) {
            return true;
        }
        let mut tries: Vec<(f64, f64)> = self.spots(m.at, lo, hi).into_iter().map(|c| (c, WINDOW)).collect();
        tries.push((m.at, 2.0 * WIDE_WINDOW));
        tries.into_iter().any(|(c, len)| self.agrees(m, c, len))
    }

    /// Uma janela a mais em `c` concorda com `m`? Entra nas confirmadas e
    /// diz se `m` ficou confiável.
    fn agrees(&mut self, m: Probe, c: f64, len: f64) -> bool {
        let p = if len > WIDE_WINDOW { self.probe(c, len, m.offset, MARGIN) } else { self.adaptive(c, m.offset, MARGIN) };
        let Some(p) = p.filter(|p| (p.offset - m.offset).abs() <= TOLERANCE) else { return false };
        self.probes.push(p);
        self.firm(&m)
    }

    /// Os lados de `a..b` que seguem fracos depois de remedidos.
    fn weak_sides(&mut self, a: Probe, b: Probe) -> Vec<Probe> {
        let sides = [(a, a.at - WIDE_WINDOW, a.at), (b, b.at, b.at + WIDE_WINDOW)];
        sides.into_iter().filter(|&(m, lo, hi)| !self.confirm(m, lo, hi)).map(|s| s.0).collect()
    }

    /// Discordância com um lado fraco mesmo remedido: não é salto. O lado
    /// fraco sai das âncoras e o trecho herda o vizinho (lacuna registrada).
    /// Sem orçamento para remedir, recusa (herdar esconderia um salto).
    fn inherit(&mut self, weak: &[Probe]) -> Result<()> {
        if self.short {
            bail!("nenhuma medida confiável perto do min {:.1} (acabou o orçamento de {} medidas)", weak[0].at / 60.0, self.budget());
        }
        let key = |p: &Probe| (frames(p.at), frames(p.offset));
        self.marks.retain(|m| !weak.iter().any(|w| key(w) == key(m)));
        self.holes += 1;
        Ok(())
    }

    /// O quadro exato do salto entre `a` e `b`.
    fn pin(&mut self, a: Probe, b: Probe) -> Result<()> {
        if self.jumps.len() >= MAX_JUMPS {
            bail!("mais de {MAX_JUMPS} saltos");
        }
        // o salto pode estar até meia janela além dos centros medidos
        let k0 = frames(a.at - a.len / 2.0).max(0) as usize;
        let k1 = (frames(b.at + b.len / 2.0).max(0) as usize).min(self.s.video.len());
        let (from, to) = (refine(self.s, k0, k1, a.offset), refine(self.s, k0, k1, b.offset));
        let gap = (from - to).max(0) as usize;
        let k = changepoint(self.s, k0, k1, from, to, gap).context("trecho curto demais para achar o salto")?;
        // o vão entre os segundos que confirmam cada atraso, procurado no intervalo todo
        let around = confirmed(self.s, k, gap, (from, to), ((k1 - k0) / FPS).max(UNCERTAIN_SCAN));
        let secs = |f: usize| f as f64 / FPS as f64;
        // vão todo calado: qualquer corte nele aplica o atraso certo; corta no meio
        let cut = around.and_then(|(lo, hi)| self.silent(lo, hi, from, to)).map(|(lo, hi)| secs(lo + hi - gap) / 2.0);
        let located = around.is_some_and(|(lo, hi)| secs(hi - gap - lo) <= MAX_UNCERTAIN);
        if cut.is_none() && !located {
            bail!(
                "o salto de {:+.2} s fica em algum ponto entre {} e {}, sem som em comum em volta para localizar (só falas; sem legenda para ancorar)",
                b.offset - a.offset,
                clock(a.at),
                clock(b.at)
            );
        }
        let (from, to) = (from as f64 / FPS as f64, to as f64 / FPS as f64);
        if let (Some(c), Some((lo, hi))) = (cut, around) {
            tracing::info!("detector de saltos: salto de {:+.2} s num vão calado ({} a {}), corte no meio: {}", to - from, clock(secs(lo)), clock(secs(hi)), clock(c));
        }
        self.jumps.push(Jump { at: cut.unwrap_or(secs(k)), from, to, cut });
        Ok(())
    }

    /// O vão `lo..hi` do vídeo (quadros) é calado: o pedaço da PT da
    /// dublagem que cai nele (de `lo + from` a `hi + to`) fica todo abaixo
    /// do limiar de silêncio e cabe o que o corte tira (salto positivo) mais
    /// as rampas dos dois lados; o vídeo, sem ataque forte. Um som dentro
    /// ficaria desalinhado se o corte caísse do lado errado. O som colado às
    /// janelas que confirmam (até 1 s, a resolução delas) é continuação
    /// delas e fica de fora. Devolve o trecho calado, no tempo do vídeo.
    fn silent(&self, lo: usize, hi: usize, from: isize, to: isize) -> Option<(usize, usize)> {
        let loud = |k: isize| !usize::try_from(k).ok().and_then(|k| self.s.pt.get(k)).is_some_and(|e| *e <= self.quiet);
        let edge = FPS as isize;
        let (d0, d1) = (lo as isize + from, hi as isize + to);
        let d0 = (d0..d0 + edge).find(|&k| !loud(k))?;
        let d1 = (d1 - edge..d1).rev().find(|&k| !loud(k))? + 1;
        let need = (to - from).max(0) + 2 * CUT_GUARD;
        let (vlo, vhi) = (usize::try_from(d0 - from).ok()?, usize::try_from(d1 - to).ok()?.min(self.busy.len() - 1));
        let ok = d1 - d0 >= need && (d0..d1).all(|k| !loud(k)) && self.busy.get(vhi) == self.busy.get(vlo);
        ok.then_some((vlo, vhi))
    }

    /// Onde cortar o salto `j`: o ponto a ±1 s mais quieto da faixa PT da
    /// dublagem dos dois lados da emenda (os 30 ms antes de onde ela pára e
    /// os 30 ms de onde recomeça; o trecho cortado não importa).
    fn quiet_cut(&self, j: &Jump) -> Result<f64> {
        let (stop, resume) = (frames(j.from), frames(j.from + (j.to - j.from).max(0.0)));
        let level = |k: isize| self.s.pt.get(k.max(0) as usize).copied().unwrap_or(f32::MAX);
        // o que fica dos dois lados da emenda: o fim antes dela e o começo depois
        let cost = |k: isize| (0..=CUT_GUARD).map(|g| level(k + stop - 1 - g).max(level(k + resume + g))).fold(f32::MIN, f32::max);
        let (lo, hi) = (frames(j.at - CUT_RADIUS), frames(j.at + CUT_RADIUS));
        let best = (lo..=hi).min_by(|a, b| cost(*a).total_cmp(&cost(*b))).context("salto fora do vídeo")?;
        if cost(best) > self.quiet {
            bail!(
                "o salto de {:+.2} s no min {:.1} cai em som contínuo na dublagem (energia {:.1} > {:.1}): cortaria fala",
                j.to - j.from,
                j.at / 60.0,
                cost(best),
                self.quiet
            );
        }
        Ok(best as f64 / FPS as f64)
    }

    /// Os trechos (atrasos no tempo do vídeo), cortes em pontos quietos.
    fn segments(&mut self) -> Result<Vec<Segment>> {
        self.jumps.sort_by(|a, b| a.at.total_cmp(&b.at));
        let first = self.marks.first().context("pontos confiáveis de menos")?.offset;
        let mut list = vec![Segment { start_video_s: 0.0, offset_s: first }];
        for j in &self.jumps {
            let start = j.cut.map_or_else(|| self.quiet_cut(j), Ok)?;
            list.push(Segment { start_video_s: start, offset_s: j.to });
        }
        Ok(list)
    }

    /// Pontos novos da conferência: em cada fatia entre a primeira e a
    /// última âncora, o centro mais ativo longe dos cortes.
    fn checkpoints(&self, segments: &[Segment]) -> Vec<f64> {
        let (Some(lo), Some(hi)) = (self.marks.first(), self.marks.last()) else { return vec![] };
        let slice = (hi.at - lo.at) / VERIFY_POINTS as f64;
        let far = |c: &f64| segment_at(segments, *c, WINDOW + CUT_RADIUS).is_some();
        let best = |i: usize| {
            let from = lo.at + slice * i as f64 + WINDOW / 2.0;
            let grid = (0..).map(move |k| from + f64::from(k)).take_while(move |c| *c <= from + slice - WINDOW);
            grid.filter(&far).max_by_key(|c| self.activity(*c, WINDOW))
        };
        (0..VERIFY_POINTS).filter_map(best).collect()
    }

    /// Mede o ponto `t` da conferência; se o atraso foge do trecho, as
    /// janelas que confirmaram (primeira e última) viram âncoras.
    fn residual(&mut self, segments: &[Segment], t: f64) -> Option<(Probe, Probe)> {
        let expected = segments[segment_at(segments, t, WINDOW + CUT_RADIUS)?].offset_s;
        let (offset, first, last) = self.measure_at(t, t - WINDOW / 2.0, t + WINDOW / 2.0, expected, MARGIN)?;
        let at = |at: f64| Probe { at, offset, sharpness: MIN_SCAN_SHARPNESS, len: WINDOW };
        // só um atraso confiável (remedido se preciso) reabre o intervalo
        ((offset - expected).abs() > TOLERANCE && self.confirm(at(first), first - WINDOW, last + WINDOW)).then(|| (at(first), at(last)))
    }

    /// Reabre só o intervalo entre as âncoras vizinhas de `first..last`:
    /// tira os saltos achados nele e busca de novo dos dois lados.
    fn reopen(&mut self, first: Probe, last: Probe) -> Result<()> {
        self.reopened += 1;
        let left = self.marks.iter().rev().find(|m| m.at < first.at).copied();
        let right = self.marks.iter().find(|m| m.at > last.at).copied();
        let (lo, hi) = (left.map_or(f64::MIN, |m| m.at), right.map_or(f64::MAX, |m| m.at));
        self.jumps.retain(|j| j.at < lo || j.at > hi);
        self.mark(first);
        self.mark(last);
        if let Some(l) = left {
            self.search(l, first)?;
        }
        right.map_or(Ok(()), |r| self.search(last, r))
    }

    /// Trechos, conferidos em laço fechado: os pontos novos com resíduo
    /// reabrem seus intervalos até nenhum sobrar.
    fn close_loop(&mut self) -> Result<Vec<Segment>> {
        for _ in 0..VERIFY_ROUNDS {
            let segments = self.segments()?;
            let off: Vec<(Probe, Probe)> = self.checkpoints(&segments).into_iter().filter_map(|t| self.residual(&segments, t)).collect();
            if off.is_empty() {
                return Ok(segments);
            }
            off.into_iter().try_for_each(|(first, last)| self.reopen(first, last))?;
        }
        bail!("a conferência ainda acha atraso fora dos trechos depois de {VERIFY_ROUNDS} rodadas")
    }

    /// Conferência virtual: cada janela confiável longe dos cortes bate com o
    /// atraso do seu trecho (uma fraca que discorda é lacuna, como as que não
    /// viram salto), e todo trecho é explicado por alguma.
    fn verify(&self, segments: &[Segment]) -> Result<()> {
        let mut explained = vec![false; segments.len()];
        for p in &self.probes {
            let Some(i) = segment_at(segments, p.at, p.len / 2.0 + CUT_RADIUS) else { continue };
            let off = (p.offset - segments[i].offset_s).abs() > TOLERANCE;
            if off && p.sharpness >= SURE_SHARPNESS {
                bail!("a janela do min {:.1} mede {:+.2} s, o trecho diz {:+.2} s", p.at / 60.0, p.offset, segments[i].offset_s);
            }
            explained[i] |= !off;
        }
        match explained.iter().position(|e| !e) {
            Some(i) => bail!("nenhuma janela confirma o trecho a partir do min {:.1}", segments[i].start_video_s / 60.0),
            None => Ok(()),
        }
    }

    /// Âncoras, busca entre vizinhas (todas: cobertura), laço fechado.
    fn run(&mut self, fast: &[Probe], duration: f64) -> Result<Vec<Segment>> {
        self.anchors(fast, duration);
        if self.marks.len() < 2 {
            bail!("pontos confiáveis de menos");
        }
        let anchors = self.marks.clone();
        anchors.windows(2).try_for_each(|w| self.search(w[0], w[1]))?;
        let segments = self.close_loop()?;
        self.verify(&segments)?;
        Ok(segments)
    }
}

/// O trecho em que `at` cai, longe (`guard` s + o tamanho do salto) dos cortes.
fn segment_at(segments: &[Segment], at: f64, guard: f64) -> Option<usize> {
    let i = segments.iter().rposition(|s| s.start_video_s <= at).unwrap_or(0);
    let near = |k: usize| segments.get(k).is_some_and(|s| k > 0 && (at - s.start_video_s).abs() <= guard + (s.offset_s - segments[k - 1].offset_s).abs());
    (!near(i) && !near(i + 1)).then_some(i)
}

/// Procura os saltos a partir dos pontos do caminho rápido (`fast`, os
/// confiáveis), também quando eles concordam (cobertura). Devolve os
/// trechos (atrasos no tempo do vídeo), as janelas confiáveis e quantas
/// janelas mediu.
pub(crate) fn scan(s: &Signals, fast: &[Probe], duration: f64) -> Result<Found> {
    let mut sc = Scan::new(s, duration);
    let segments = sc.run(fast, duration)?;
    tracing::info!(
        "detector de saltos: {} medidas de janela (orçamento {}), {} confirmadas, {} lacunas sem medida, {} reaberturas",
        sc.used,
        sc.budget(),
        sc.probes.len(),
        sc.holes,
        sc.reopened
    );
    Ok(Found { segments, probes: sc.probes, measures: sc.used })
}

/// Pedaços da dublagem para a junção (`join`), no tempo dela já na
/// velocidade do vídeo: (silêncio antes, início, fim) em s. Salto negativo
/// (o vídeo tem cena a mais): silêncio e a dublagem recomeça onde parou.
pub(crate) fn pieces(segments: &[Segment], speed: f64) -> Vec<(f64, f64, Option<f64>)> {
    let offset = |i: usize| segments[i].offset_s / speed;
    let piece = |i: usize| {
        let silence = (if i == 0 { -offset(0) } else { offset(i - 1) - offset(i) }).max(0.0);
        let end = segments.get(i + 1).map(|n| n.start_video_s + offset(i));
        (silence, segments[i].start_video_s + silence + offset(i), end)
    };
    (0..segments.len()).map(piece).collect()
}

/// Tempo da dublagem (s, no arquivo dela) → tempo do vídeo, pelos mesmos
/// pedaços do `join` (o que cai num trecho cortado gruda no fim do anterior).
pub(crate) fn dub_to_video(t: f64, segments: &[Segment], speed: f64) -> f64 {
    let p = pieces(segments, speed);
    let i = p.iter().rposition(|(_, start, _)| start * speed <= t).unwrap_or(0);
    let offset = segments[i].offset_s / speed;
    let v = t / speed - offset;
    p[i].2.map_or(v, |end| v.min(end - offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_of_agreeing_probes() {
        let c = |v: &[(f64, f64)]| consensus(&v.iter().map(|&(at, offset)| Probe { at, offset, sharpness: 9.0, len: WINDOW }).collect::<Vec<_>>()).map(|c| summary(&c));
        assert_eq!(c(&[(10.0, 3.0)]), None);
        assert_eq!(c(&[(10.0, 3.0), (30.0, 3.05)]), Some((3.05, 10.0, 30.0)));
        // um valor isolado não decide
        assert_eq!(c(&[(10.0, 3.0), (30.0, 3.7)]), None);
        assert_eq!(c(&[(10.0, 3.7), (30.0, 3.02), (50.0, 3.0)]), Some((3.02, 30.0, 50.0)));
        assert_eq!(c(&[(10.0, 1.0), (30.0, 3.0), (50.0, 5.0)]), None);
    }

    #[test]
    fn line_is_speed_step_is_not() {
        assert!(is_line(&[(300.0, 3.0), (720.0, 3.42), (1140.0, 3.84)]));
        // Lazarus S01E13: degrau
        assert!(!is_line(&[(300.0, 3.01), (720.0, 3.68), (1140.0, 3.68)]));
        assert!(!is_line(&[(300.0, 3.0), (720.0, 3.0), (1140.0, 3.0)]));
    }

    #[test]
    fn pieces_cut_and_pad() {
        let seg = |s, o| Segment { start_video_s: s, offset_s: o };
        // atraso inicial 3 s; +0,67 s no min 8; −1,5 s no min 12
        let p = pieces(&[seg(0.0, 3.0), seg(480.0, 3.67), seg(720.0, 2.17)], 1.0);
        assert_eq!(p[0], (0.0, 3.0, Some(483.0)));
        assert!((p[1].1 - 483.67).abs() < 1e-9 && (p[1].2.unwrap() - 723.67).abs() < 1e-9);
        assert!((p[2].0 - 1.5).abs() < 1e-9 && (p[2].1 - 723.67).abs() < 1e-9 && p[2].2.is_none());
        // atraso inicial negativo: silêncio na frente
        assert_eq!(pieces(&[seg(0.0, -2.0)], 1.0)[0], (2.0, 0.0, None));
        // tempo da dublagem → vídeo
        let s = [seg(0.0, 3.0), seg(480.0, 3.67)];
        assert!((dub_to_video(103.0, &s, 1.0) - 100.0).abs() < 1e-9);
        assert!((dub_to_video(503.67, &s, 1.0) - 500.0).abs() < 1e-9);
        // dentro do trecho cortado: gruda no corte
        assert!((dub_to_video(483.3, &s, 1.0) - 480.0).abs() < 1e-9);
    }

    /// `n` ataques normalizados de energia sorteada (3-9, log) a cada 10 ms.
    fn noisy(n: usize, seed: u32) -> Vec<f32> {
        let mut x = seed;
        let energy: Vec<f32> = (0..=n)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                3.0 + 6.0 * ((x >> 16) & 0xffff) as f32 / 65535.0
            })
            .collect();
        crate::mux::onsets(&energy)
    }

    fn anchor(at: f64, offset: f64) -> Probe {
        Probe { at, offset, sharpness: 20.0, len: 120.0 }
    }

    #[test]
    fn weak_point_slides_to_activity() {
        // dublagem 3 s adiante; vídeo e dublagem sem nenhum ataque a ±30 s do min 5
        let mut video = noisy(60_000, 1);
        video[27_000..33_000].iter_mut().for_each(|x| *x = 0.0);
        let dub: Vec<f32> = noisy(300, 2).into_iter().chain(video.iter().copied()).collect();
        let s = Signals { video: &video, dub: &dub, pt: &dub };
        let mut sc = Scan::new(&s, 600.0);
        let (offset, first, last) = sc.measure_at(300.0, 240.0, 360.0, 3.0, MARGIN).unwrap();
        assert!((offset - 3.0).abs() < 0.011, "{offset}");
        // nem 20 s nem 40 s no ponto: a medida veio de fora do silêncio
        assert!((first - 300.0).abs() >= 30.0 && (last - 300.0).abs() >= 30.0, "{first} {last}");
        // memorizada: medir de novo não gasta janela
        let used = sc.used;
        assert_eq!(sc.measure_at(300.0, 240.0, 360.0, 3.0, MARGIN).map(|m| m.0), Some(offset));
        assert_eq!(sc.used, used);
    }

    #[test]
    fn verification_reopens_the_interval() {
        // +0,6 s no s 500 e −0,6 s no s 560, entre âncoras que concordam a
        // menos que a cobertura (a busca não mede ali); o trecho entre os
        // saltos é o mais ativo, e a conferência cai nele
        let mut video = noisy(80_000, 1);
        video[50_500..55_500].iter_mut().for_each(|x| *x *= 3.0);
        let mut dub: Vec<f32> = noisy(300, 2);
        dub.extend(&video[..50_000]);
        dub.extend(noisy(60, 3));
        dub.extend(&video[50_000..56_000]);
        dub.extend(&video[56_060..]);
        let mut pt = dub.clone();
        pt[50_300 - 50..50_360 + 50].iter_mut().for_each(|x| *x = -9.0);
        pt[56_360 - 50..56_360 + 110].iter_mut().for_each(|x| *x = -9.0);
        let s = Signals { video: &video, dub: &dub, pt: &pt };
        let mut sc = Scan::new(&s, 800.0);
        let segments = sc.run(&[anchor(450.0, 3.0), anchor(650.0, 3.0)], 800.0).unwrap();
        assert!(sc.reopened >= 1, "{segments:?}");
        let truth = [(0.0, 3.0), (500.0, 3.6), (560.0, 3.0)];
        assert_eq!(segments.len(), 3, "{segments:?}");
        assert!(segments.iter().zip(truth).all(|(s, (at, o))| (s.start_video_s - at).abs() <= 1.0 && (s.offset_s - o).abs() < 0.011), "{segments:?}");
    }

    #[test]
    fn a_jump_side_needs_strong_and_repeated_windows() {
        let (video, dub) = (noisy(10_000, 1), noisy(10_000, 2));
        let s = Signals { video: &video, dub: &dub, pt: &dub };
        let mut sc = Scan::new(&s, 100.0);
        let w = |at, offset, sharpness| Probe { at, offset, sharpness, len: WINDOW };
        // E13: duas fracas concordando num atraso errado não são um lado confiável
        sc.probes = vec![w(1330.0, 3.86, 7.4), w(1364.0, 3.83, 5.7)];
        assert!(!sc.firm(&w(1330.0, 3.86, 7.4)));
        // uma forte sozinha também não; com outra que concorda, sim
        sc.probes = vec![w(700.0, 3.68, 14.4)];
        assert!(!sc.firm(&sc.probes[0].clone()));
        sc.probes.push(w(720.0, 3.68, 6.0));
        assert!(sc.firm(&w(700.0, 3.68, 14.4)));
        // separadas por uma discordante, não se somam
        sc.probes.insert(1, w(710.0, 3.01, 20.0));
        assert!(!sc.firm(&w(700.0, 3.68, 14.4)));
        // a janela longa (120 s) do caminho rápido vale sozinha
        sc.probes = vec![anchor(1205.0, 3.68)];
        assert!(sc.firm(&anchor(1205.0, 3.68)));
        // lado fraco: sai das âncoras, lacuna registrada, sem salto
        sc.marks = vec![anchor(1205.0, 3.68), w(1330.0, 3.86, 7.4)];
        sc.inherit(&[w(1330.0, 3.86, 7.4)]).unwrap();
        assert_eq!((sc.marks.len(), sc.holes, sc.jumps.len()), (1, 1, 0));
    }

    #[test]
    fn silence_must_fit_what_the_cut_removes() {
        // PT: 20 % calada no começo (o limiar fica no silêncio), som no resto,
        // e um vão calado de `len` quadros a partir do 5000 da dublagem
        let gap = |len: usize| {
            let mut pt = vec![9.0f32; 10_000];
            pt[..2_000].fill(0.0);
            pt[5_000..5_000 + len].fill(0.0);
            pt
        };
        let video = vec![0.0f32; 10_000];
        let check = |len: usize, from: isize, to: isize| {
            let pt = gap(len);
            let s = Signals { video: &video, dub: &pt, pt: &pt };
            let sc = Scan::new(&s, 100.0);
            // o vão do vídeo cujo pedaço da dublagem é exatamente o calado
            let lo = (5_000 - from) as usize;
            sc.silent(lo, (5_000 + len as isize - to) as usize, from, to).is_some()
        };
        // +0,67 s: cabe o que sai (67 quadros) mais 3 de rampa de cada lado
        assert!(check(73, 300, 367));
        assert!(!check(72, 300, 367));
        // −0,67 s (entra silêncio): só as rampas
        assert!(check(6, 367, 300));
        assert!(!check(5, 367, 300));
        // um quadro com som dentro: não
        let mut pt = gap(400);
        pt[5_200] = 9.0;
        let s = Signals { video: &video, dub: &pt, pt: &pt };
        assert!(Scan::new(&s, 100.0).silent(4_700, 5_033, 300, 367).is_none());
    }

    #[test]
    fn budget_grows_with_jumps_and_has_a_ceiling() {
        // dublagem sem relação com o vídeo: nada mede, o orçamento acaba
        let (video, dub) = (noisy(60_000, 1), noisy(60_000, 9));
        let s = Signals { video: &video, dub: &dub, pt: &dub };
        let mut sc = Scan::new(&s, 600.0);
        assert_eq!(sc.budget(), BUDGET + 2 * 3);
        let err = sc.run(&[anchor(100.0, 3.0), anchor(500.0, 4.0)], 600.0).unwrap_err();
        assert!(sc.used <= sc.budget(), "{} {}", sc.used, sc.budget());
        assert!(format!("{err:#}").contains("nenhuma medida confiável"), "{err:#}");
        // cada salto achado libera mais janelas, nunca acima do teto
        sc.jumps = vec![Jump { at: 0.0, from: 0.0, to: 0.0, cut: None }; 10];
        assert_eq!(sc.budget(), MAX_BUDGET);
        // gastas todas, uma janela nova não é medida
        sc.used = sc.budget();
        assert!(sc.probe(50.0, WINDOW, 0.0, MARGIN).is_none() && sc.short);
    }
}

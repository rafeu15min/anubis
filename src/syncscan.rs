//! Detector de saltos de sincronia: dublagem e vídeo de cortes diferentes.
//!
//! Quando os três pontos do `check_sync` (`mux.rs`) discordam, a diferença
//! costuma ser um degrau: um trecho a mais numa das versões (Lazarus S01E13:
//! 3,01 s até o min ~8 e 3,68 s depois). Tudo em memória, sobre os ataques e a
//! energia a cada 10 ms das faixas já decodificadas, no tempo do vídeo (a
//! dublagem já esticada pela velocidade):
//! 1. Âncoras: os pontos do caminho rápido e as pontas (5 % e 95 %).
//! 2. Entre âncoras que discordam, bisseção: mede o meio (janela de 20 s, ou
//!    40 s se o pico sair pouco nítido; as janelas de mais ataques primeiro;
//!    mediana de 2-3 vizinhas, um valor isolado não é salto). Igual ao da
//!    esquerda → o salto está à direita; igual ao da direita → à esquerda;
//!    um terceiro valor → um salto em cada metade.
//! 3. Com o intervalo do tamanho de uma janela, o quadro do salto sai da
//!    concordância quadro a quadro com um atraso antes e o outro depois.
//! 4. Corte no ponto mais quieto da faixa PT da dublagem a ±1 s dele; sem
//!    ponto quieto, recusa (cortaria fala).
//! 5. Conferência: os trechos explicam todas as janelas medidas (≤ 0,1 s).
//!
//! Convenção dos atrasos (como no `join`): t_dublagem = t_vídeo + atraso;
//! salto positivo = a dublagem tem conteúdo a mais (corta), negativo = o
//! vídeo tem cena a mais (entra silêncio).

use crate::mux::{FPS, TOLERANCE, locate};
use anyhow::{Context, Result, bail};
use serde::Serialize;

/// janela da bisseção, e a maior quando o pico sai pouco nítido (s)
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
const MAX_JUMPS: usize = 3;
const MAX_JUMP: f64 = 10.0;
/// medidas de janela por conferência (fora as três do caminho rápido)
const BUDGET: usize = 40;
/// janelas tentadas por ponto (as de mais ataques da metade central do
/// intervalo, a meia janela umas das outras)
const CANDIDATES: usize = 6;
/// pontas conferidas além dos pontos do caminho rápido (fração da duração)
const EDGES: [f64; 2] = [0.05, 0.95];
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
/// (afinados ao quadro).
#[derive(Debug, Clone, Copy)]
struct Jump {
    at: f64,
    from: f64,
    to: f64,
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

/// Incerteza (s) do salto no quadro `at`: do fim do último segundo antes
/// dele que confirma `from` ao começo do primeiro depois (passado o vídeo
/// sem par) que confirma `to`. Só falas em volta: nada confirma.
fn uncertainty(s: &Signals, at: usize, gap: usize, from: isize, to: isize) -> f64 {
    let before = (1..=UNCERTAIN_SCAN).find(|i| at.checked_sub(i * FPS).is_some_and(|k| window_z(s, k, from) >= MIN_WINDOW_Z));
    let after = (0..UNCERTAIN_SCAN).find(|i| window_z(s, at + gap + i * FPS, to) >= MIN_WINDOW_Z);
    before.zip(after).map_or(f64::INFINITY, |(b, a)| (b - 1 + a) as f64)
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

struct Scan<'a> {
    s: &'a Signals<'a>,
    /// ataques fortes do vídeo acumulados: a atividade de uma janela em O(1)
    busy: Vec<u32>,
    /// medidas confirmadas por outra (para a conferência)
    probes: Vec<Probe>,
    used: usize,
    jumps: Vec<Jump>,
}

impl<'a> Scan<'a> {
    fn new(s: &'a Signals<'a>) -> Self {
        let busy = std::iter::once(0).chain(s.video.iter().scan(0u32, |acc, &x| {
            *acc += u32::from(x > BUSY_ONSET);
            Some(*acc)
        })).collect();
        Self { s, busy, probes: vec![], used: 0, jumps: vec![] }
    }

    fn activity(&self, center: f64, len: f64) -> u32 {
        let max = self.busy.len() - 1;
        let (a, b) = ((frames(center - len / 2.0).max(0) as usize).min(max), (frames(center + len / 2.0).max(0) as usize).min(max));
        self.busy[b] - self.busy[a]
    }

    /// Centros de janela na metade central de `lo..hi`: os de mais ataques
    /// primeiro, a meia janela uns dos outros (conteúdos diferentes).
    fn candidates(&self, lo: f64, hi: f64, len: f64) -> Vec<f64> {
        let duration = self.s.video.len() as f64 / FPS as f64;
        let quarter = (hi - lo) / 4.0;
        let (from, to) = ((lo + quarter).max(len / 2.0), (hi - quarter).min(duration - len / 2.0));
        let mut all: Vec<f64> = (0..).map(|i| from + f64::from(i)).take_while(|c| *c <= to).collect();
        all.sort_by_key(|c| std::cmp::Reverse(self.activity(*c, len)));
        let mut chosen: Vec<f64> = vec![];
        for c in all {
            if chosen.len() < CANDIDATES && chosen.iter().all(|x| (x - c).abs() >= len / 2.0) {
                chosen.push(c);
            }
        }
        chosen
    }

    /// Uma medida (conta no orçamento); guarda as confiáveis.
    fn probe(&mut self, center: f64, len: f64, guess: f64, search: f64) -> Result<Option<Probe>> {
        if self.used >= BUDGET {
            bail!("passou de {BUDGET} medidas");
        }
        self.used += 1;
        Ok(probe(self.s.video, self.s.dub, center - len / 2.0, len, guess, search).filter(|p| p.sharpness >= MIN_SCAN_SHARPNESS))
    }

    /// O atraso no meio de `lo..hi`: janelas de `len` s, mais ativas
    /// primeiro (sem nitidez, a próxima ativa); pára em duas que concordam ou
    /// na mediana de três. Também onde ficaram as que concordaram.
    fn measure_with(&mut self, lo: f64, hi: f64, guess: f64, search: f64, len: f64) -> Result<Option<(f64, f64, f64)>> {
        let mut good = vec![];
        for c in self.candidates(lo, hi, len) {
            let Some(p) = self.probe(c, len, guess, search)? else { continue };
            good.push(p);
            if consensus(&good).is_some() || good.len() >= 3 {
                break;
            }
        }
        let Some(close) = consensus(&good) else { return Ok(None) };
        // só as que concordaram entram na conferência
        self.probes.extend(&close);
        Ok(Some(summary(&close)))
    }

    /// Como `measure_with`, com janela de 20 s e, sem nitidez, de 40 s.
    fn measure_near(&mut self, lo: f64, hi: f64, guess: f64, search: f64) -> Result<Option<(f64, f64, f64)>> {
        if let Some(m) = self.measure_with(lo, hi, guess, search, WINDOW)? {
            return Ok(Some(m));
        }
        self.measure_with(lo, hi, guess, search, WIDE_WINDOW)
    }

    /// Pontos do caminho rápido confiáveis + as pontas, em ordem.
    fn anchors(&mut self, fast: &[Probe], duration: f64) -> Result<Vec<Probe>> {
        let mut list: Vec<Probe> = fast.to_vec();
        self.probes.extend(fast);
        for m in EDGES.map(|f| duration * f) {
            let Some(near) = list.iter().min_by(|a, b| (a.at - m).abs().total_cmp(&(b.at - m).abs())) else { break };
            let guess = near.offset;
            if let Some((offset, at, _)) = self.measure_near(m - 2.0 * WIDE_WINDOW, m + 2.0 * WIDE_WINDOW, guess, MARGIN)? {
                list.push(Probe { at, offset, sharpness: MIN_SCAN_SHARPNESS, len: WINDOW });
            }
        }
        list.sort_by(|a, b| a.at.total_cmp(&b.at));
        Ok(list)
    }

    /// Bisseção entre duas medidas que discordam.
    fn bisect(&mut self, a: Probe, b: Probe) -> Result<()> {
        let step = b.offset - a.offset;
        if step.abs() > MAX_JUMP {
            bail!("salto de {step:+.1} s perto do min {:.0} (máximo {MAX_JUMP:.0} s)", (a.at + b.at) / 120.0);
        }
        if b.at - a.at <= WINDOW {
            return self.pin(a, b);
        }
        let measured = self.measure_near(a.at, b.at, (a.offset + b.offset) / 2.0, step.abs() / 2.0 + MARGIN)?;
        let Some((offset, first, last)) = measured else {
            if b.at - a.at <= PIN_LIMIT {
                return self.pin(a, b);
            }
            bail!("nenhuma medida confiável entre os min {:.1} e {:.1}", a.at / 60.0, b.at / 60.0);
        };
        let mid = |at: f64| Probe { at: at.clamp(a.at, b.at), offset, sharpness: MIN_SCAN_SHARPNESS, len: WINDOW };
        // igual à esquerda: o salto vem depois da última janela que concordou
        match ((offset - a.offset).abs() <= TOLERANCE, (offset - b.offset).abs() <= TOLERANCE) {
            (true, _) => self.bisect(mid(last), b),
            (_, true) => self.bisect(a, mid(first)),
            _ => self.bisect(a, mid(first)).and_then(|()| self.bisect(mid(last), b)),
        }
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
        if uncertainty(self.s, k, gap, from, to) > MAX_UNCERTAIN {
            bail!("o salto de {:+.2} s fica em algum ponto entre {} e {}, sem som em comum em volta para localizar (só falas)", b.offset - a.offset, clock(a.at), clock(b.at));
        }
        let secs = |f: isize| f as f64 / FPS as f64;
        self.jumps.push(Jump { at: secs(k as isize), from: secs(from), to: secs(to) });
        Ok(())
    }

    /// Onde cortar o salto `j`: o ponto a ±1 s mais quieto da faixa PT da
    /// dublagem dos dois lados da emenda (os 30 ms antes de onde ela pára e
    /// os 30 ms de onde recomeça; o trecho cortado não importa).
    fn quiet_cut(&self, j: &Jump, threshold: f32) -> Result<f64> {
        let (stop, resume) = (frames(j.from), frames(j.from + (j.to - j.from).max(0.0)));
        let level = |k: isize| self.s.pt.get(k.max(0) as usize).copied().unwrap_or(f32::MAX);
        // o que fica dos dois lados da emenda: o fim antes dela e o começo depois
        let cost = |k: isize| (0..=CUT_GUARD).map(|g| level(k + stop - 1 - g).max(level(k + resume + g))).fold(f32::MIN, f32::max);
        let (lo, hi) = (frames(j.at - CUT_RADIUS), frames(j.at + CUT_RADIUS));
        let best = (lo..=hi).min_by(|a, b| cost(*a).total_cmp(&cost(*b))).context("salto fora do vídeo")?;
        if cost(best) > threshold {
            bail!(
                "o salto de {:+.2} s no min {:.1} cai em som contínuo na dublagem (energia {:.1} > {:.1}): cortaria fala",
                j.to - j.from,
                j.at / 60.0,
                cost(best),
                threshold
            );
        }
        Ok(best as f64 / FPS as f64)
    }

    /// Os trechos (atrasos no tempo do vídeo), cortes em pontos quietos.
    fn segments(&mut self, first: f64) -> Result<Vec<Segment>> {
        self.jumps.sort_by(|a, b| a.at.total_cmp(&b.at));
        let threshold = percentile(self.s.pt, QUIET_PERCENTILE);
        let mut list = vec![Segment { start_video_s: 0.0, offset_s: first }];
        for j in &self.jumps {
            list.push(Segment { start_video_s: self.quiet_cut(j, threshold)?, offset_s: j.to });
        }
        Ok(list)
    }

    /// Conferência virtual: cada janela confiável longe dos cortes bate com o
    /// atraso do seu trecho, e todo trecho é explicado por alguma.
    fn verify(&self, segments: &[Segment]) -> Result<()> {
        let mut explained = vec![false; segments.len()];
        for p in &self.probes {
            let Some(i) = segment_at(segments, p.at, p.len / 2.0 + CUT_RADIUS) else { continue };
            if (p.offset - segments[i].offset_s).abs() > TOLERANCE {
                bail!("a janela do min {:.1} mede {:+.2} s, o trecho diz {:+.2} s", p.at / 60.0, p.offset, segments[i].offset_s);
            }
            explained[i] = true;
        }
        match explained.iter().position(|e| !e) {
            Some(i) => bail!("nenhuma janela confirma o trecho a partir do min {:.1}", segments[i].start_video_s / 60.0),
            None => Ok(()),
        }
    }
}

/// O trecho em que `at` cai, longe (`guard` s + o tamanho do salto) dos cortes.
fn segment_at(segments: &[Segment], at: f64, guard: f64) -> Option<usize> {
    let i = segments.iter().rposition(|s| s.start_video_s <= at).unwrap_or(0);
    let near = |k: usize| segments.get(k).is_some_and(|s| k > 0 && (at - s.start_video_s).abs() <= guard + (s.offset_s - segments[k - 1].offset_s).abs());
    (!near(i) && !near(i + 1)).then_some(i)
}

/// Procura os saltos a partir dos pontos do caminho rápido (`fast`, os
/// confiáveis). Devolve os trechos (atrasos no tempo do vídeo) e as janelas
/// confiáveis medidas.
pub(crate) fn scan(s: &Signals, fast: &[Probe], duration: f64) -> Result<(Vec<Segment>, Vec<Probe>)> {
    let mut sc = Scan::new(s);
    let anchors = sc.anchors(fast, duration)?;
    if anchors.len() < 2 {
        bail!("pontos confiáveis de menos");
    }
    for w in anchors.windows(2).filter(|w| (w[1].offset - w[0].offset).abs() > TOLERANCE) {
        sc.bisect(w[0], w[1])?;
    }
    let segments = sc.segments(anchors[0].offset)?;
    sc.verify(&segments)?;
    tracing::info!("detector de saltos: {} medidas de janela, {} confirmadas", sc.used, sc.probes.len());
    Ok((segments, sc.probes))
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
}

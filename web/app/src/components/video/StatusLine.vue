<script setup>
// O andamento de um título no servidor: estado, barra, dublagem embutindo,
// e a oferta do legendado quando não há versão dublada.
import { computed } from 'vue';
import { V, acceptSubbed } from '../../lib/videos.js';
import { pct } from '../../lib/util.js';

const props = defineProps({ k: String, st: Object });

const STATE = { not_requested: 'Ainda não pedido', searching: 'Procurando uma versão compatível…', downloading: 'Baixando', importing: 'Entrando na biblioteca…', available: 'Disponível' };
// a dublagem automática (ou um pedido avulso pela API) embutindo o áudio PT-BR
const MUX = { downloading: 'Dublagem: baixando', checking: 'Dublagem: conferindo a sincronia…', joining: 'Dublagem: embutindo…', importing: 'Dublagem: entrando na biblioteca…', done: 'Dublagem embutida', failed: 'Não deu para embutir a dublagem' };

// pedido parado em "procurando": por que nada serviu, em palavras simples (sem
// contagens nem nomes de fontes; motivo que o servidor não traduziu fica de fora)
const KNOWN = new Set(['sem áudio em português', 'qualidade fora do perfil', 'não é melhor que o arquivo atual', 'poucas fontes', 'tamanho fora do limite']);
function versionsText(v) {
  if (v.approved > 0) return 'Versão encontrada: o download começa em instantes';
  const down = v.indexers_down?.length ? ' · algumas fontes estão fora do ar' : '';
  if (v.found === 0) return 'Nenhuma versão encontrada agora' + down;
  const why = v.reasons.map(([r]) => r).filter((r) => KNOWN.has(r));
  if (v.no_seeders) why.push('sem fontes');
  return (why.length ? `Nenhuma versão serve ainda: ${why.join(', ')}` : 'Nenhuma versão serve ainda') + down;
}

const mux = computed(() => (props.st?.mux && props.st.mux.step !== 'done' ? props.st.mux : null));
const muxText = computed(() => {
  const m = mux.value;
  let t = MUX[m.step] || m.step;
  if (m.step === 'downloading') t += m.auto ? ` ${pct(m.audio.progress)}` : ` · vídeo ${pct(m.video.progress)} · dublagem ${pct(m.audio.progress)}`;
  // atraso e velocidade medidos ficam na API; a tela só diz se precisou corrigir
  if (m.sync && m.step !== 'failed') t += Math.abs(m.sync.offset) < 0.05 && Math.abs(m.sync.speed - 1) <= 1e-6 ? ' · já em sincronia' : ' · sincronia corrigida';
  return t;
});
const muxDone = computed(() => (mux.value.auto ? mux.value.audio.progress : (mux.value.video.progress + mux.value.audio.progress) / 2));

const text = computed(() => {
  const st = props.st;
  let t = STATE[st.state] || st.state;
  if (st.state === 'searching' && st.versions) t = versionsText(st.versions);
  if (st.state === 'downloading' && st.progress != null) t += ` ${pct(st.progress)}` + (st.eta ? ` · falta ${st.eta}` : '');
  if (st.episodes) t += ` · ${st.episodes[0]}/${st.episodes[1]} episódios`;
  return t;
});
</script>

<template>
  <template v-if="mux">
    <span class="state">{{ muxText }}</span>
    <div v-if="mux.step === 'downloading'" class="progress"><i :style="{ width: (muxDone * 100).toFixed(1) + '%' }"></i></div>
  </template>
  <template v-else-if="st && st.state !== 'available'">
    <span class="state">{{ text }}</span>
    <div v-if="st.progress != null" class="progress"><i :style="{ width: (st.progress * 100).toFixed(1) + '%' }"></i></div>
    <small v-if="st.note" class="meta wide">{{ st.note }}</small>
    <template v-if="st.offerSubbed">
      <span class="state wide" style="color: var(--warn)">Nenhuma versão dublada encontrada.</span>
      <button :disabled="V.busy['subbed:' + k]" @click="acceptSubbed(k)">{{ V.busy['subbed:' + k] ? 'Instalando…' : 'Instalar legendado' }}</button>
      <small class="meta wide">Baixa a versão legendada agora e troca pela dublada se ela surgir.</small>
    </template>
  </template>
</template>

<style>
.wide { flex-basis: 100%; }
</style>

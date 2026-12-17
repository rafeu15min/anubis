<script setup>
// Aviso laranja da dublagem automática que ainda não achou (GET /autodub):
// o motivo, a próxima tentativa e, num toque, tenta agora (POST /autodub/…).
import { computed, onMounted } from 'vue';
import { V, dubNow, loadAutodub } from '../../lib/videos.js';

const props = defineProps({ k: String });
onMounted(() => loadAutodub());

// o código do servidor em palavras simples; o detalhe técnico (`note`) fica
// na API e no log, não na tela
const WHY = {
  pending_tracks: 'faltou conferir o áudio de algumas versões',
  parse_failed: 'algumas versões não puderam ser lidas',
  dht_down: 'a busca extra não respondeu',
  no_source: 'nenhuma versão dublada encontrada',
  sync_failed: 'a dublagem encontrada não bateu com o vídeo',
  no_seeders: 'a dublagem encontrada está sem fontes',
  other: 'a busca não deu certo desta vez',
};
const a = computed(() => V.autodub[props.k]);
const job = computed(() => !!a.value?.job && !['done', 'failed'].includes(a.value.job.step));
const searching = computed(() => !!V.dub[props.k]?.searching || job.value);
const error = computed(() => V.dub[props.k]?.error);
const why = computed(() => WHY[a.value?.reason] || WHY.other);
const hhmm = (d) => d.toLocaleTimeString('pt-BR', { hour: '2-digit', minute: '2-digit' });
const when = computed(() => {
  const at = new Date((a.value?.next || 0) * 1000), min = Math.round((at - Date.now()) / 60e3);
  if (min <= 0) return 'Nova tentativa na próxima busca';
  if (min < 60) return `Nova tentativa em ${min} min`;
  const days = Math.round((new Date(at).setHours(0, 0, 0, 0) - new Date().setHours(0, 0, 0, 0)) / 864e5);
  if (days === 0) return `Nova tentativa hoje às ${hhmm(at)}`;
  if (days === 1) return `Nova tentativa amanhã às ${hhmm(at)}`;
  return `Nova tentativa em ${at.toLocaleDateString('pt-BR', { day: '2-digit', month: '2-digit' })} às ${hhmm(at)}`;
});
const show = computed(() => searching.value || error.value || !!a.value?.note);
function retry() { if (!searching.value) dubNow(props.k); }
</script>

<template>
  <button v-if="show" type="button" class="dubwarn" :aria-disabled="searching" @click="retry">
    <i class="i" :class="searching ? 'i-microphone' : 'i-retry'" aria-hidden="true"></i>
    <span aria-live="polite">
      <template v-if="searching"><b>Dublagem:</b> {{ job ? 'encontrada, juntando com o vídeo…' : 'procurando…' }}</template>
      <template v-else-if="error"><b>Não deu para pedir a dublagem agora.</b> <u>Tentar de novo</u></template>
      <template v-else>
        <b>Sem dublagem ainda:</b> {{ why }}. {{ when }}. <u>Tentar agora</u>
      </template>
    </span>
  </button>
</template>

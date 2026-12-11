<script setup>
// Aviso laranja da dublagem automática que ainda não achou (GET /autodub):
// o motivo, quando tenta de novo e, num toque, tenta agora (POST /autodub/…).
import { computed, onMounted } from 'vue';
import { V, dubNow, loadAutodub } from '../../lib/videos.js';

const props = defineProps({ k: String });
onMounted(() => loadAutodub());

// o código do servidor em palavras simples (a nota fica de detalhe)
const WHY = {
  pending_tracks: 'o Anime Tosho ainda não respondeu sobre as faixas de áudio de algumas versões',
  parse_failed: 'o Sonarr/Radarr não respondeu sobre algumas versões',
  dht_down: 'a busca na DHT (bitmagnet) não respondeu',
  no_source: 'nenhuma versão dublada nas fontes',
  sync_failed: 'a dublagem achada não bateu com o vídeo',
  no_seeders: 'a dublagem achada não tem ninguém compartilhando',
};
const a = computed(() => V.autodub[props.k]);
const job = computed(() => !!a.value?.job && !['done', 'failed'].includes(a.value.job.step));
const searching = computed(() => !!V.dub[props.k]?.searching || job.value);
const error = computed(() => V.dub[props.k]?.error);
const why = computed(() => WHY[a.value?.reason] || a.value?.note);
const hhmm = (d) => d.toLocaleTimeString('pt-BR', { hour: '2-digit', minute: '2-digit' });
const when = computed(() => {
  const at = new Date((a.value?.next || 0) * 1000), min = Math.round((at - Date.now()) / 60e3);
  if (min <= 0) return 'Tenta de novo na próxima passada';
  if (min < 60) return `Tenta de novo em ${min} min`;
  const days = Math.round((new Date(at).setHours(0, 0, 0, 0) - new Date().setHours(0, 0, 0, 0)) / 864e5);
  if (days === 0) return `Tenta de novo hoje às ${hhmm(at)}`;
  if (days === 1) return `Tenta de novo amanhã às ${hhmm(at)}`;
  return `Tenta de novo em ${at.toLocaleDateString('pt-BR', { day: '2-digit', month: '2-digit' })} às ${hhmm(at)}`;
});
const show = computed(() => searching.value || error.value || !!a.value?.note);
function retry() { if (!searching.value) dubNow(props.k); }
</script>

<template>
  <button v-if="show" type="button" class="dubwarn" :aria-disabled="searching" @click="retry">
    <i class="i" :class="searching ? 'i-microphone' : 'i-retry'" aria-hidden="true"></i>
    <span aria-live="polite">
      <template v-if="searching"><b>Dublagem:</b> {{ job ? 'achada, juntando com o vídeo…' : 'procurando…' }}</template>
      <template v-else-if="error"><b>Não deu para pedir a dublagem:</b> {{ error }}. <u>Tentar de novo</u></template>
      <template v-else>
        <b>Dublagem não achada:</b> {{ why }}. {{ when }} · <u>tentar agora</u>
        <small v-if="why !== a.note">{{ a.note }}</small>
      </template>
    </span>
  </button>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue';

const props = defineProps<{ title: string }>();
const count = ref(0);

function increment(): void {
  count.value += 1;
}
</script>

<template>
  <section class="counter">
    <h2>{{ props.title }}: {{ count }}</h2>
    <button @click="increment">Add one</button>
  </section>
</template>

<style scoped>
.counter {
  padding: 1rem;
}

.counter h2 {
  margin: 0;
}
</style>

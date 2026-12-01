<script lang="ts">
	let count = $state(0);

	function increment(): void {
		count += 1;
	}

	class Greeter {
		greet(who: string): string {
			return `Hello, ${who}!`;
		}
	}
</script>

<h1>Hello {new Greeter().greet('world')}</h1>
<button onclick={increment}>Clicked {count} times</button>

{#if count > 3}
	<p>That is a lot.</p>
{/if}

<style>
	h1 {
		color: rebeccapurple;
	}

	button:hover {
		font-weight: bold;
	}
</style>

<script lang="ts">
  import { bar } from "./bar.svelte";
</script>

<footer class="quiet">
  <p>Free and open source, MIT license. In beta until 1.0.</p>
  <label><input type="checkbox" bind:checked={bar.keys} /> Page shortcuts: j, k, gg, G and y</label>
</footer>

<style>
  footer {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    gap: 0.4rem 2rem;
    padding-block: 1.25rem;
    font-size: 0.95rem;
  }
  label {
    display: inline-flex;
    align-items: center;
    gap: 0.55rem;
    min-height: 1.75rem;
    cursor: pointer;
  }
  input {
    display: grid;
    flex: none;
    place-items: center;
    width: 1.1rem;
    height: 1.1rem;
    margin: 0;
    border: 1.5px solid var(--quiet);
    border-radius: 0;
    appearance: none;
    cursor: pointer;
  }
  input:checked {
    border-color: var(--accent);
    background: var(--accent);
  }
  input:checked::before {
    content: "";
    width: 0.3rem;
    height: 0.6rem;
    margin-top: -0.15rem;
    border: solid var(--on-accent);
    border-width: 0 2px 2px 0;
    rotate: 45deg;
  }
</style>

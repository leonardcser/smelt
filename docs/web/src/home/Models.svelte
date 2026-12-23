<script lang="ts">
  // Accounts and servers smelt runs on.
  import openai from "@fortawesome/fontawesome-free/svgs/brands/openai.svg?raw";
  import copilot from "simple-icons/icons/githubcopilot.svg?raw";
  import ollama from "simple-icons/icons/ollama.svg?raw";
  import claude from "../icons/agent/claude-code.svg?raw";
  import gemini from "../icons/brand/gemini.svg?raw";
  import kimi from "../icons/brand/kimi.svg?raw";
  import llamacpp from "../icons/brand/llamacpp.svg?raw";
  import openrouter from "../icons/brand/openrouter.svg?raw";

  const models = [
    { name: "ChatGPT", icon: openai },
    { name: "Claude Code", icon: claude },
    { name: "Gemini", icon: gemini },
    { name: "GitHub Copilot", icon: copilot },
    { name: "Kimi Code", icon: kimi },
    { name: "OpenRouter", icon: openrouter },
    { name: "Ollama", icon: ollama },
    { name: "llama.cpp", icon: llamacpp },
  ];
</script>

<ul class="models" aria-label="Works with">
  {#each models as m (m.name)}
    <li><span class="icon" aria-hidden="true">{@html m.icon}</span>{m.name}</li>
  {/each}
</ul>

<style>
  ul {
    display: flex;
    flex-wrap: wrap;
    gap: 0.6rem 1.75rem;
  }
  li {
    display: flex;
    align-items: center;
    gap: 0.55rem;
    white-space: nowrap;
  }
</style>

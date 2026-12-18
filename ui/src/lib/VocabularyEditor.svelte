<script lang="ts">
  // The one active vocabulary, for every channel of the session.
  //
  // A single box rather than one per channel — see `vocabulary.ts` for why.
  // Editable during a session: the running one takes the edit from its next
  // segment on, because a misheard cue name is noticed while it is said.

  import { DEFAULT_VOCABULARY, estimatedTokens, lengthWarning, TOKEN_LIMIT } from "./vocabulary";

  interface Props {
    vocabulary: string;
    locked: boolean;
    /// The active model has no prompt (Parakeet, Qwen3-ASR), so nothing typed
    /// here reaches it. The box stays editable: the list is kept for the next
    /// whisper session rather than thrown away.
    ignored?: "parakeet" | "qwen" | null;
  }

  let { vocabulary = $bindable(), locked, ignored = null }: Props = $props();

  let tokens = $derived(estimatedTokens(vocabulary));
  let warning = $derived(lengthWarning(vocabulary));
</script>

<section class="panel">
  <header>
    <h2>Vocabulary</h2>
    <span class="count">
      <!-- "about", because this is a heuristic and not whisper's tokeniser —
           see `estimatedTokens`. -->
      about {tokens} of {TOKEN_LIMIT} tokens
    </span>
    <button
      class="action"
      onclick={() => (vocabulary = DEFAULT_VOCABULARY)}
      disabled={locked || vocabulary === DEFAULT_VOCABULARY}
    >
      Reset
    </button>
  </header>

  <p class="hint">Terms whisper should expect on every channel.</p>

  {#if ignored}
    <p class="warn ignored">
      The model in use, {ignored === "qwen" ? "Qwen3-ASR" : "Parakeet"}, does not read a vocabulary —
      these terms only apply when a whisper model is selected.
    </p>
  {/if}

  <textarea bind:value={vocabulary} rows="3" disabled={locked}></textarea>

  {#if warning}
    <p class="warn">{warning}</p>
  {/if}
</section>

<style>
  .hint {
    margin: 0 0 0.4rem;
    font-size: 0.8rem;
    color: var(--text-dim);
  }

  textarea {
    width: 100%;
    background: var(--bg);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 0.3rem;
    padding: 0.4rem 0.5rem;
    font: inherit;
    font-size: 0.85rem;
    resize: vertical;
  }

  .warn {
    color: #f2b544;
    font-size: 0.8rem;
    margin: 0.5rem 0 0;
  }

  .warn.ignored {
    margin: 0 0 0.4rem;
  }

  button {
    background: var(--accent);
    color: #12141a;
    border: none;
    border-radius: 0.3rem;
    padding: 0.3rem 0.8rem;
    font: inherit;
    font-weight: 600;
    cursor: pointer;
  }

  button:disabled {
    opacity: 0.5;
    cursor: default;
  }
</style>

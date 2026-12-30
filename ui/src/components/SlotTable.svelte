<script lang="ts">
  // The requests in the slots of one backend, and their speeds added up. Backends for images or
  // videos have no tokens.
  import { duration, NONE, number, speed } from "../lib/format.ts";
  import type { SlotPrompt } from "../lib/types.ts";

  let {
    slots,
    now,
    text,
  }: { slots: SlotPrompt[]; now: number; text: boolean } = $props();

  const rate = (value: number | null, estimated: boolean | undefined) =>
    value === null ? NONE : `${estimated ? "≈ " : ""}${speed(value)}`;
  const sum = (key: "prefill_tps" | "tg_tps", list: SlotPrompt[]) => {
    const known = list.filter((slot) => slot[key] !== null);
    return known.length
      ? speed(known.reduce((total, slot) => total + slot[key]!, 0))
      : NONE;
  };
  // A slot is reading its prompt until the first token of the answer.
  const reading = $derived(slots.filter((slot) => !slot.completion_tokens));
  const generating = $derived(slots.filter((slot) => slot.completion_tokens));
  const running = (slot: SlotPrompt) =>
    duration(Math.max(0, now - slot.started_at));
</script>

{#if !slots.length}
  <p class="muted slot-details">No slot is in use.</p>
{:else}
  <div class="slot-details">
    <div class="scroll">
      <table>
        <thead>
          <tr>
            <th scope="col">Key</th>
            {#each text ? ["Context", "Generated", "Prefill t/s", "Generation t/s", "Running"] : ["Running"] as title (title)}
              <th scope="col" class="number">{title}</th>
            {/each}
          </tr>
        </thead>
        <tbody>
          {#each slots as slot, i (i)}
            <tr>
              <th scope="row">{slot.name}</th>
              {#if text}
                <td class="number">{number(slot.prompt_tokens)}</td>
                <td class="number">{number(slot.completion_tokens)}</td>
                <td class="number">
                  {rate(slot.prefill_tps, slot.prefill_estimated)}
                </td>
                <td class="number">{rate(slot.tg_tps, slot.tg_estimated)}</td>
              {/if}
              <td class="number">{running(slot)}</td>
            </tr>
          {/each}
        </tbody>
        {#if text}
          <tfoot>
            <tr>
              <th scope="row">Now, added up</th>
              <td colspan="2"></td>
              <td class="number">{sum("prefill_tps", reading)}</td>
              <td class="number">{sum("tg_tps", generating)}</td>
              <td></td>
            </tr>
          </tfoot>
        {/if}
      </table>
    </div>
    {#if text}
      <p class="hint">
        ≈ is estimated by llama-lb. Requests without streaming report their
        numbers only when they end.
      </p>
    {/if}
  </div>
{/if}

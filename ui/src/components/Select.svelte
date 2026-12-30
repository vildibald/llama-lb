<script lang="ts">
  // A list of a filter with "all" as the first option.
  interface Props {
    label: string;
    /** A chosen value stays even when it is not among them. */
    options: [string, string][];
    value: string;
    onchange: (value: string) => void;
  }

  let { label, options, value, onchange }: Props = $props();

  const all = $derived<[string, string][]>([
    ["", "All"],
    ...options,
    ...(value && !options.some(([id]) => id === value)
      ? [[value, value] as [string, string]]
      : []),
  ]);
</script>

<label class="filter">
  {label}
  <select {value} onchange={(event) => onchange(event.currentTarget.value)}>
    {#each all as [id, text] (id)}
      <option value={id} selected={id === value}>{text}</option>
    {/each}
  </select>
</label>

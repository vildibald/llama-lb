<script lang="ts">
  import Entries, { type Tools } from "../components/Entries.svelte";
  import { api, explain } from "../lib/api.ts";
  import type { Field } from "../lib/fields.ts";
  import { duration } from "../lib/format.ts";
  import type { Account, Settings } from "../lib/types.ts";

  type Data = { main: unknown };

  const load = async (signal: AbortSignal): Promise<Data> => ({
    main: (await api<Settings>("settings", { signal }))["openrouter"]?.[
      "default_account"
    ],
  });

  function actions(
    { id }: Account,
    _: Data,
    { say }: Tools,
  ): [string, () => void][] {
    const run = async () => {
      say("info", `Asking OpenRouter with ${id}…`);
      try {
        const result = await api<{
          ok: boolean;
          model: string;
          duration_ms: number;
          message: string;
        }>(`openrouter/${encodeURIComponent(id)}/test`, { method: "POST" });
        if (result.ok) {
          say(
            "info",
            `${id} works: ${result.model} answered in ${duration(result.duration_ms)}.`,
          );
        } else say("error", `${id} does not work: ${result.message}`);
      } catch (error) {
        say("error", explain(error));
      }
    };
    return [["Test", () => void run()]];
  }

  const fields = (): Field[] => [
    {
      name: "id",
      label: "Id",
      type: "text",
      required: true,
      createOnly: true,
      hint: "A short name. It cannot be changed later.",
    },
    { name: "api_key", label: "OpenRouter key", type: "secret" },
    {
      name: "default_model",
      label: "Default model",
      type: "text",
      required: true,
      placeholder: "vendor/model",
      hint: "Used unless an API key names another one.",
    },
  ];
</script>

<Entries
  path="openrouter"
  kind="openrouter_account"
  noun="OpenRouter account"
  {load}
  titles={["Account", "Key", "Default model"]}
  {actions}
  {fields}
>
  {#snippet cells(account: Account, { main }: Data)}
    <th scope="row">
      {main === account.id ? `${account.id} (default)` : account.id}
    </th>
    <td>{account.api_key ?? "none"}</td>
    <td>{account.default_model}</td>
  {/snippet}
</Entries>

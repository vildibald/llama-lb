<script lang="ts">
  // The user's own keys. The answer also has what the user may choose from.
  import Entries from "../components/Entries.svelte";
  import InstallPanel from "../components/InstallPanel.svelte";
  import NewKey from "../components/NewKey.svelte";
  import State from "../components/State.svelte";
  import { api } from "../lib/api.ts";
  import type { Field } from "../lib/fields.ts";
  import { mebibytes, NONE, time } from "../lib/format.ts";
  import {
    CODE,
    FILES,
    keyFields,
    MODEL_FALLBACK,
    modelsText,
    OPENROUTER_FALLBACK,
    WEB_SEARCH,
  } from "../lib/keys.ts";
  import type { ApiKey, MyKeys } from "../lib/types.ts";

  function fields(mine: MyKeys, item: ApiKey | undefined): Field[] {
    const all: (Field | false | undefined)[] = [
      {
        name: "name",
        label: "Name",
        type: "text",
        required: true,
        hint: "What uses the key.",
      },
      ...keyFields,
      {
        name: "models",
        label: "Models",
        type: "several",
        initial: ["*"],
        any: "All models you may use, also new ones",
        // A model that is gone or not allowed any more stays, so that it can be unchecked.
        options: [
          ...new Set([
            ...mine.models,
            ...(item?.models ?? []).filter((name) => name !== "*"),
          ]),
        ],
      },
      {
        name: "max_slots",
        label: "Maximum slots",
        type: "number",
        min: 1,
        required: false,
        hint: `How many local slots the key may hold at once. ${mine.max_slots ? `Empty: up to the ${mine.max_slots} that all your keys share.` : "Empty: no limit."}`,
      },
      mine.allow_model_fallback && {
        name: "allow_model_fallback",
        label: "Model fallback",
        type: "check",
        text: MODEL_FALLBACK,
        initial: true,
      },
      mine.openrouter_fallback && {
        name: "openrouter_fallback",
        label: "OpenRouter fallback",
        type: "check",
        text: OPENROUTER_FALLBACK,
        initial: true,
      },
      mine.web_search && {
        name: "web_search",
        label: "Web search",
        type: "check",
        text: WEB_SEARCH,
      },
      mine.files && {
        name: "files",
        label: "Files",
        type: "check",
        text: FILES,
        hint: mine.max_storage_mb
          ? `All your files together may take ${mine.max_storage_mb} MiB.`
          : "",
      },
      mine.code_interpreter && {
        name: "code_interpreter",
        label: "Code",
        type: "check",
        text: CODE,
      },
      {
        name: "mcp_servers",
        label: "MCP servers",
        type: "several",
        initial: [],
        any: "All MCP servers you may use, also new ones",
        hint: "Whose tools the mcp tool of Responses may call.",
        options: [
          ...new Set([
            ...mine.mcp_servers,
            ...(item?.mcp_servers ?? []).filter((id) => id !== "*"),
          ]),
        ],
      },
    ];
    return all.filter(
      (field): field is Field =>
        !!field &&
        !(
          field.type === "several" &&
          field.name === "mcp_servers" &&
          !field.options.length
        ),
    );
  }
</script>

<p class="muted">
  Keys for your own programs. All of them together stay within the limits of
  your account.
</p>
<Entries
  path="my/keys"
  noun="API key"
  ownOnly
  load={(signal) => api<MyKeys>("my/keys", { signal })}
  titles={["Name", "Key", "Models", "Files", "Last used", "Expires", "State"]}
  {fields}
>
  {#snippet cells(key: ApiKey)}
    <th scope="row">{key.name || key.id}</th>
    <td>{key.key_prefix ? `${key.key_prefix}…` : NONE}</td>
    <td>{modelsText(key)}</td>
    <td>{mebibytes(key.file_bytes)}</td>
    <td>{time(key.last_used_at)}</td>
    <td>{time(key.expires_at)}</td>
    <td><State item={key} /></td>
  {/snippet}
  {#snippet created({ id, key })}
    <NewKey {id} secret={key!} />
  {/snippet}
  {#snippet more()}
    <InstallPanel />
  {/snippet}
</Entries>

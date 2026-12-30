<script lang="ts">
  import Entries from "../components/Entries.svelte";
  import InstallPanel from "../components/InstallPanel.svelte";
  import NewKey from "../components/NewKey.svelte";
  import State from "../components/State.svelte";
  import { api } from "../lib/api.ts";
  import type { Field, Option } from "../lib/fields.ts";
  import { mebibytes, NONE, time } from "../lib/format.ts";
  import {
    choices,
    keyFields,
    limitFields,
    modelsText,
    type Choices,
  } from "../lib/keys.ts";
  import type { ApiKey, List } from "../lib/types.ts";

  type Data = Choices & { users: string[] };

  async function load(signal: AbortSignal): Promise<Data> {
    const [data, users] = await Promise.all([
      choices(signal),
      api<List<{ username: string }>>("users", { signal }),
    ]);
    return { ...data, users: users.items.map((u) => u.username) };
  }

  const fields = (data: Data, item: ApiKey | undefined): Field[] => [
    {
      name: "name",
      label: "Name",
      type: "text",
      required: true,
      hint: "Who or what uses the key.",
    },
    // Keys of the YAML file belong to nobody.
    ...(item?.origin?.in_yaml
      ? []
      : [
          {
            name: "user",
            label: "User",
            type: "select" as const,
            options: [
              ["", "Nobody"] as Option,
              ...data.users.map((u): Option => [u, u]),
            ],
            hint: "The limits of a standard user apply to the key, and deleting the user deletes it.",
          },
        ]),
    ...keyFields,
    ...limitFields(data, {
      slots: "How many local slots the key may hold at once.",
      space:
        "For all files of the key together. The keys of a standard user also share the space of the user.",
      who: item?.user
        ? "For the key of a standard user, the account and model set for the user apply."
        : undefined,
    }),
  ];
</script>

<Entries
  path="keys"
  kind="api_key"
  noun="API key"
  {load}
  titles={[
    "Name",
    "User",
    "Key",
    "Models",
    "Files",
    "Last used",
    "Expires",
    "State",
  ]}
  {fields}
>
  {#snippet cells(key: ApiKey)}
    <th scope="row">{key.name || key.id}</th>
    <td>{key.user ?? NONE}</td>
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

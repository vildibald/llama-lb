<script lang="ts">
  import Entries, { type Tools } from "../components/Entries.svelte";
  import State from "../components/State.svelte";
  import SyncCard from "../components/SyncCard.svelte";
  import { api, explain } from "../lib/api.ts";
  import type { Field, Option } from "../lib/fields.ts";
  import { time } from "../lib/format.ts";
  import {
    choices,
    limitFields,
    modelsText,
    type Choices,
  } from "../lib/keys.ts";
  import type { ListedUser, User } from "../lib/types.ts";

  let { user: me }: { user: User } = $props();

  const ROLES: Option[] = [
    ["standard", "Standard: issues own API keys"],
    ["admin", "Admin: manages everything"],
  ];

  async function password(user: ListedUser, tools: Tools) {
    const fresh = prompt(
      `New password for ${user.username}, at least 12 characters:`,
    );
    if (!fresh) return;
    try {
      await api(`users/${user.id}/password`, {
        method: "POST",
        body: { password: fresh },
      });
      tools.say(
        "info",
        `The password of ${user.username} was changed, and their sessions have ended.`,
      );
    } catch (error) {
      tools.say("error", explain(error));
    }
  }

  const fields = (data: Choices, user: ListedUser | undefined): Field[] => [
    {
      name: "username",
      label: "Username",
      type: "text",
      required: true,
      createOnly: true,
    },
    {
      name: "password",
      label: "Password, at least 12 characters",
      type: "secret",
      required: true,
      minlength: 12,
      createOnly: true,
      hint: me.rauthy
        ? "Rauthy asks for 14 characters with upper case, lower case and a digit."
        : "The user can change it on the account page.",
    },
    ...(me.rauthy
      ? [
          {
            name: "email",
            label: "Email for single sign-on",
            type: "text" as const,
            createOnly: true,
            hint: "Filled in: the account is created in Rauthy too, and the user logs in there. Empty: a password user.",
          },
        ]
      : []),
    // The single sign-on would set it again at the next login.
    ...(user?.sso
      ? []
      : [
          {
            name: "role",
            label: "Role",
            type: "select" as const,
            options: ROLES,
            initial: "standard",
          },
        ]),
    ...limitFields(data, {
      slots: "How many local slots all keys of the user may hold together.",
      space: "For the files of all keys of the user together.",
    }),
  ];
</script>

<p class="muted">
  Standard users issue their own API keys, within the limits set here. The
  limits do not apply to admins.
</p>
<Entries
  path="users"
  label={(user: ListedUser) => user.username}
  noun="user"
  ownOnly
  removal={(name) => `Delete ${name} and all their API keys for good?`}
  load={choices}
  titles={[
    "Username",
    "Role",
    "Login",
    "API keys",
    "Models",
    "Last login",
    "State",
  ]}
  {fields}
  actions={(user, _, tools) =>
    user.id === me.id || user.sso
      ? []
      : [["Set password", () => void password(user, tools)]]}
  createdText={({ username }) =>
    `${username} was created and can log in on this page.`}
>
  {#snippet cells(user: ListedUser)}
    <th scope="row">{user.username}</th>
    <td>{user.role === "admin" ? "Admin" : "Standard"}</td>
    <td>{user.sso ? "Single sign-on" : "Password"}</td>
    <td>{user.keys}</td>
    <td>{user.role === "admin" ? "all" : modelsText(user)}</td>
    <td>{time(user.last_login_at)}</td>
    <td><State item={user} /></td>
  {/snippet}
  {#snippet more(_: Choices, tools: Tools)}
    {#if me.rauthy}<SyncCard {tools} />{/if}
  {/snippet}
</Entries>

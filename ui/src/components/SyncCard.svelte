<script lang="ts">
  // Accounts at Rauthy that have no user here, to add them.
  import { api, explain } from "../lib/api.ts";
  import type { SsoAccount } from "../lib/types.ts";
  import type { Tools } from "./Entries.svelte";

  let { tools }: { tools: Tools } = $props();

  const ROLES: [string, string][] = [
    ["standard", "Standard: issues own API keys"],
    ["admin", "Admin: manages everything"],
  ];

  let busy = $state(false);
  let found = $state.raw<{
    accounts: SsoAccount[];
    updated: string[];
    problems: string[];
  } | null>(null);
  let roles = $state<Record<string, string>>({});
  let adding = $state<string | null>(null);

  async function run() {
    busy = true;
    try {
      const answer = await api<NonNullable<typeof found>>("users/sync", {
        method: "POST",
      });
      roles = Object.fromEntries(
        answer.accounts.map((a) => [a.id, a.role ?? "standard"]),
      );
      found = answer;
      await tools.reload();
    } catch (error) {
      tools.say("error", explain(error));
    }
    busy = false;
  }

  async function add(account: SsoAccount) {
    adding = account.id;
    try {
      await api("users/import", {
        method: "POST",
        body: { id: account.id, role: roles[account.id] },
      });
      found = {
        ...found!,
        accounts: found!.accounts.filter((other) => other.id !== account.id),
      };
      await tools.reload();
      tools.say(
        "info",
        `${account.username} was added. Give them API keys on the API keys page.`,
      );
    } catch (error) {
      tools.say("error", explain(error));
    }
    adding = null;
  }
</script>

<section class="card">
  <h2>Single sign-on</h2>
  <p class="muted">
    Takes over roles from Rauthy and lists the accounts that have no user here.
  </p>
  <div>
    <button type="button" disabled={busy} onclick={run}>
      Sync with Rauthy
    </button>
  </div>
  <div class="stack">
    {#if found}
      {#if found.updated.length}
        <p>New role from Rauthy: {found.updated.join(", ")}</p>
      {/if}
      {#each found.problems as text (text)}
        <p class="message warning">{text}</p>
      {/each}
      {#if found.accounts.length}
        <div class="scroll">
          <table>
            <thead>
              <tr>
                {#each ["Username", "Email", "Role", ""] as title (title)}
                  <th scope="col">{title}</th>
                {/each}
              </tr>
            </thead>
            <tbody>
              {#each found.accounts as account (account.id)}
                <tr>
                  <th scope="row">{account.username}</th>
                  <td>
                    {account.enabled
                      ? account.email
                      : `${account.email} (disabled)`}
                  </td>
                  <td>
                    <select
                      aria-label="Role of {account.username}"
                      bind:value={roles[account.id]}
                    >
                      {#each ROLES as [value, text] (value)}
                        <option {value}>{text}</option>
                      {/each}
                    </select>
                  </td>
                  <td class="actions">
                    <button
                      type="button"
                      aria-label="Add {account.username}"
                      disabled={adding === account.id}
                      onclick={() => add(account)}
                    >
                      Add
                    </button>
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {:else}
        <p class="muted">Every account in Rauthy has a user here.</p>
      {/if}
    {/if}
  </div>
</section>

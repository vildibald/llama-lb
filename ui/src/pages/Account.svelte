<script lang="ts">
  import Message from "../components/Message.svelte";
  import MoveCard from "../components/MoveCard.svelte";
  import { api, explain, SIGNED_OUT } from "../lib/api.ts";
  import { time } from "../lib/format.ts";
  import type { User } from "../lib/types.ts";

  let { user }: { user: User } = $props();

  let current = $state("");
  let fresh = $state("");
  let again = $state("");
  let result = $state<{ kind: "info" | "error"; text: string } | null>(null);

  async function change(event: SubmitEvent) {
    event.preventDefault();
    if (fresh !== again) {
      result = { kind: "error", text: "The new passwords differ." };
      return;
    }
    try {
      await api("password", { method: "POST", body: { current, new: fresh } });
      current = fresh = again = "";
      result = {
        kind: "info",
        text: "Password changed. Your other sessions have ended.",
      };
    } catch (error) {
      result = { kind: "error", text: explain(error) };
    }
  }

  async function logout() {
    await api("logout", { method: "POST" });
    window.dispatchEvent(new Event(SIGNED_OUT));
  }
</script>

<p>
  Logged in as {user.username}. Last login: {time(user.last_login_at)}.
  <button type="button" onclick={logout}>Log out</button>
</p>
{#if user.sso}
  <p class="muted">
    Your password and your role are set at the single sign-on.
  </p>
{:else}
  <form class="card narrow" onsubmit={change}>
    <h2>Change password</h2>
    <label for="current">Current password</label>
    <input
      id="current"
      type="password"
      autocomplete="current-password"
      required
      bind:value={current}
    />
    <label for="new">New password, at least 12 characters</label>
    <input
      id="new"
      type="password"
      autocomplete="new-password"
      required
      minlength="12"
      bind:value={fresh}
    />
    <label for="again">New password again</label>
    <input
      id="again"
      type="password"
      autocomplete="new-password"
      required
      bind:value={again}
    />
    <div>
      {#if result}<Message {...result} />{/if}
    </div>
    <button class="primary">Change password</button>
  </form>
{/if}
{#if user.can_connect}
  <MoveCard {user} done={() => location.reload()} />
{/if}

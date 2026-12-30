<script lang="ts">
  // Moves a user with a password to the single sign-on.
  import { api, explain } from "../lib/api.ts";
  import type { User } from "../lib/types.ts";
  import Message from "./Message.svelte";

  interface Props {
    user: User;
    /** The password, right after a login with it. */
    known?: string;
    /** Called after the move. */
    done: () => void;
    /** Called when the user does not want to move now; without it, there is no such button. */
    later?: () => void;
  }

  let { user, known, done, later }: Props = $props();

  let email = $state("");
  let current = $state((() => known ?? "")());
  let fresh = $state("");
  let busy = $state(false);
  let failure = $state("");

  /** Sends the browser to the provider, to use an account there from now on. */
  const connect = () => location.assign("api/oidc-login?connect=1");

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    busy = true;
    failure = "";
    try {
      await api("move", {
        method: "POST",
        body: { email, current, new: fresh || undefined },
      });
      done();
    } catch (error) {
      failure = explain(error);
    } finally {
      busy = false;
    }
  }
</script>

{#snippet intro()}
  <h2>Move to single sign-on</h2>
  <p>
    From then on, you log in there and your password here stops working. Your
    API keys stay as they are.
  </p>
{/snippet}

{#snippet existing()}
  <p class="hint">
    Have an account there already?
    <button type="button" onclick={connect}>Connect it</button>
  </p>
{/snippet}

{#snippet skip()}
  {#if later}<button type="button" onclick={later}>Later</button>{/if}
{/snippet}

{#if !user.can_move}
  <section class="card narrow">
    {@render intro()}
    {@render existing()}
    {@render skip()}
  </section>
{:else}
  <form class="card narrow" onsubmit={submit}>
    {@render intro()}
    <label for="move-email">Email, which is your username there</label>
    <input
      id="move-email"
      type="email"
      autocomplete="email"
      required
      bind:value={email}
    />
    {#if known === undefined}
      <label for="move-current">Current password</label>
      <input
        id="move-current"
        type="password"
        autocomplete="current-password"
        required
        bind:value={current}
      />
    {/if}
    <label for="move-new">New password, if you want another one</label>
    <input
      id="move-new"
      type="password"
      autocomplete="new-password"
      bind:value={fresh}
    />
    <div aria-live="polite">
      {#if failure}<Message kind="error" text={failure} />{/if}
    </div>
    <button class="primary" disabled={busy}>Move</button>
    {@render skip()}
    {@render existing()}
  </form>
{/if}

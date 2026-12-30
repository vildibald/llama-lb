<script lang="ts">
  import { onMount } from "svelte";

  import Message from "../components/Message.svelte";
  import MoveCard from "../components/MoveCard.svelte";
  import { api, explain, ApiError } from "../lib/api.ts";
  import { takeSsoError } from "../lib/sso.ts";
  import type { User } from "../lib/types.ts";

  interface Props {
    /** Loads the user and leaves this page. */
    done: () => Promise<void>;
    /** Why the last session ended. */
    note?: string | undefined;
  }

  let { done, note }: Props = $props();

  const sso = takeSsoError();
  let username = $state("");
  let password = $state("");
  let busy = $state(false);
  let result = $state<{ kind: "info" | "error"; text: string } | null>(
    (() =>
      sso
        ? { kind: "error" as const, text: sso }
        : note
          ? { kind: "info" as const, text: note }
          : null)(),
  );
  let provider = $state("");
  let moving = $state.raw<User | null>(null);
  let passwordInput = $state<HTMLInputElement>()!;
  let usernameInput = $state<HTMLInputElement>()!;

  /**
   * Makes the browser remember the key for the usage page, as if it had asked for it. If it does
   * not, it asks on that page. Unlike in a link, the key does not get into the history.
   */
  function rememberKey(url: string, name: string, key: string) {
    return new Promise((resolve) => {
      const request = new XMLHttpRequest();
      // A colon would end the username, which does not matter there.
      request.open("GET", url, true, name.replaceAll(":", " "), key);
      request.onloadend = resolve;
      request.send();
    });
  }

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    busy = true;
    result = null;
    try {
      const answer = await api<{ redirect?: string }>("login", {
        method: "POST",
        body: { username, password },
      });
      if (answer.redirect) {
        await rememberKey(answer.redirect, username, password);
        location.assign(answer.redirect);
        return;
      }
      const user = await api<User>("me");
      if (user.can_move) {
        moving = user;
        return;
      }
      await done();
    } catch (error) {
      // The login worked, but the browser did not keep the cookie.
      const lost =
        error instanceof ApiError &&
        error.status === 401 &&
        error.message === "not logged in";
      result = {
        kind: "error",
        text: lost
          ? "The browser refused the session cookie. Open this page over HTTPS or on localhost."
          : explain(error),
      };
      password = "";
      passwordInput.focus();
    } finally {
      busy = false;
    }
  }

  onMount(() => {
    usernameInput.focus();
    // Without an answer there is only the form, which then shows what is wrong.
    api<{ sso?: string | null }>("login-options").then(
      (options) => (provider = options.sso ?? ""),
      () => {},
    );
  });
</script>

<main class="login">
  <h1>llama-lb</h1>
  {#if moving}
    <MoveCard user={moving} known={password} {done} later={done} />
  {:else}
    {#if provider}
      <section class="card">
        <button
          type="button"
          class="primary"
          onclick={() => location.assign("api/oidc-login")}
        >
          {provider}
        </button>
      </section>
    {/if}
    <form class="card" onsubmit={submit}>
      <label for="username">Username</label>
      <input
        id="username"
        autocomplete="username"
        required
        bind:this={usernameInput}
        bind:value={username}
      />
      <label for="password">Password</label>
      <input
        id="password"
        type="password"
        autocomplete="current-password"
        required
        bind:this={passwordInput}
        bind:value={password}
      />
      <div>
        {#if result}<Message {...result} />{/if}
      </div>
      <button class={{ primary: !provider }} disabled={busy}>Log in</button>
      <p class="hint">
        With an API key: its name as the username, and the key as the password.
      </p>
    </form>
  {/if}
</main>

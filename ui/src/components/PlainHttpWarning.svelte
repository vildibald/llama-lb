<script lang="ts">
  import { isPlainHttp } from "../lib/install.ts";
</script>

{#if isPlainHttp(location.protocol, location.hostname)}
  <p class="warning">
    This page is on plain HTTP. Install commands are refused over plain HTTP
    from other machines; set server.public_url to an https:// URL (or put the
    proxy in server.trusted_proxies and send X-Forwarded-Proto) before copying
    them.
  </p>
{/if}

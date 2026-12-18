.. _configuration_keyless:

*******
Keyless
*******

**optional**, **type**: :external+values:ref:`keyless client <conf_value_keyless_client>`

Process-wide Cloudflare Keyless client used for OpenSSL external private keys.
The client and its request pool are created on first use and are not rebuilt
when the configuration is reloaded.

OpenSSL servers opt in with their own ``use_keyless`` boolean. A certificate
that sets ``external_private_key`` uses this client when that switch is on.
The switch requires this section.

On ``http_expose``, ``http_guard``, and ``tls_proxy``, a site may set
:ref:`use_tenant_keyless <conf_site_use_tenant_keyless>`. That uses the site
tenant's :ref:`keyless <conf_auth_user_keyless>` client. If the switch is
off, or the tenant has no keyless client, the certificate follows the server
switch and this process-wide client.

An :ref:`auditor <conf_auditor_use_keyless>` uses the same switch for TLS
interception. The forged leaf private key is still issued and kept as the
local fallback. TLCP interception keeps the issued local key.

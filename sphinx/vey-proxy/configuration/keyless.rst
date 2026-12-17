.. _configuration_keyless:

*******
Keyless
*******

**optional**, **type**: map | str

Process-wide Cloudflare Keyless client used for OpenSSL external private keys.
The client and its request pool are created on first use and are not rebuilt
when the configuration is reloaded.

A string value is a single upstream address. The default port is ``2407``.
A map accepts:

* ``addr`` / ``addrs``: upstream address or a list of addresses
* ``tls`` / ``tls_client``: OpenSSL client config for the keyless connection
* ``tls_name``: TLS server name
* ``tcp_keepalive``
* ``connect_timeout``
* ``request_timeout``
* ``response_timeout``
* ``request_buffer_size``
* ``connection_pool`` / ``pool``
* ``max_request_count``
* ``max_alive_time``
* ``max_concurrent_requests``
* ``graceful_close_wait``
* ``wait_new_channel``
* ``unix_socket``: Unix socket path, on Unix only

OpenSSL servers opt in with their own ``use_keyless`` boolean. A certificate
that sets ``external_private_key`` requires that switch, and the switch
requires this section. Site certificates on that server use the same client.

An :ref:`auditor <conf_auditor_use_keyless>` uses the same switch for TLS
interception. The forged leaf private key is still issued and kept as the
local fallback. TLCP interception keeps the issued local key.

.. _configuration_keyless:

*******
Keyless
*******

**optional**, **type**: :external+values:ref:`keyless client <conf_value_keyless_client>`

Process-wide Cloudflare Keyless client used for OpenSSL external private keys.
The client and its request pool are created on first use and are not rebuilt
when the configuration is reloaded.

Servers opt in with their own ``use_keyless`` boolean. A certificate that sets
``external_private_key`` requires that switch, and the switch requires this
section.

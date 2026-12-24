.. _configuration_auth_user_group_ldap:

LDAP
====

This group authenticates users against a remote LDAP server by using simple
bind.

Static and dynamic users are still supported. LDAP verifies the presented
password, then ``vey-proxy`` loads the rest of the user policy from the static
list, the dynamic source, or ``unmanaged_user``.

The following common keys are supported:

* :ref:`name <conf_auth_user_group_name>`
* :ref:`type <conf_auth_user_group_type>`
* :ref:`static users <conf_auth_user_group_static_users>`
* :ref:`source <conf_auth_user_group_source>`
* :ref:`cache <conf_auth_user_group_cache>`
* :ref:`refresh_interval <conf_auth_user_group_refresh_interval>`
* :ref:`anonymous_user <conf_auth_user_group_anonymous_user>`

ldap_url
--------

**required**, **type**: LDAP URL

LDAP URL in the form ``<schema>://<server_name>:[<port>]/<base_dn>``.
The schema must be either ``ldap`` or ``ldaps``. The default port is ``389``
for ``ldap`` and ``636`` for ``ldaps``.

tls_client
----------

**optional**, **type**: :external+values:ref:`openssl tls client config <conf_value_openssl_tls_client_config>`

TLS parameters for the local TLS client.
If set to an empty map, the default configuration is used.

If the LDAP URL uses the ``ldap`` scheme and this field is set, ``STARTTLS`` is
used.

If the schema is ``ldaps``, a default TLS client config is created
automatically even when this field is omitted.

**default**: not set

tls_name
--------

**optional**, **type**: :external+values:ref:`tls name <conf_value_tls_name>`

TLS server name used to verify peer certificates.

If not set, the host part of each peer will be used.

**default**: not set

username_attribute
------------------

**optional**, **type**: string

LDAP attribute name used to build the bind DN.

When ``upn_suffix`` is not set, the bind name is
``<username_attribute>=<username>,<base_dn>``. The username is escaped as an
RFC 4514 DN attribute value. The most common attribute is ``uid`` while some
LDAP servers may use ``cn``.

This key is used only for DN bind. If ``upn_suffix`` is set, the bind uses a
user principal name and this attribute is ignored.

**default**: uid

upn_suffix
----------

**optional**, **type**: string

User principal name suffix used to build the LDAP bind name.

If set, the bind name is ``<username>@<upn_suffix>`` and ``username_attribute``
/ base DN are not used for the bind. Write the suffix without ``@``, for
example ``example.net``. A username that already contains ``@`` is left
unchanged. Local static, dynamic, and unmanaged user lookup still uses the
original client username.

**default**: not set

unmanaged_user
--------------

**optional**, **type**: :ref:`user <configuration_auth_user>`

Configures and enables unmanaged users.

This is a template user configuration for users who authenticate successfully
with LDAP but are not defined in either the static or dynamic user lists.

If not set, only static or dynamic users will be allowed.

**default**: not set

max_message_size
----------------

**optional**, **type**: :external+values:ref:`humanize usize <conf_value_humanize_usize>`

Maximum message size accepted when parsing responses from the LDAP server.

**default**: 256

connect_timeout
---------------

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Timeout for establishing the TCP connection to the LDAP server.

**default**: 4s

response_timeout
----------------

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Timeout while reading responses from the LDAP server.

**default**: 2s

connection_pool
---------------

**optional**, **type**: :external+values:ref:`connection pool <conf_value_connection_pool_config>`

Connection-pool configuration.

**default**: set with default value, **alias**: pool

queue_channel_size
------------------

**optional**, **type**: non-zero usize

Queue channel size used when authenticating a client request against the LDAP
server.

**default**: 64

queue_wait_timeout
------------------

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Timeout while authenticating a client request against the LDAP server.

**default**: 4s

cache_user_count
----------------

**optional**, **type**: non-zero usize

Maximum number of users stored in the thread-local LRU cache.

**default**: 128

cache_expire_time
-----------------

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Expiration time for valid passwords in the thread-local LRU cache.

**default**: 5min

Example
-------

.. code-block:: yaml

   name: corp-ldap
   type: ldap
   ldap_url: ldaps://ldap.example.net/dc=example,dc=net
   username_attribute: uid
   cache_user_count: 256
   cache_expire_time: 10min
   unmanaged_user:
     name: ldap-template
     explicit_sites: []

For UPN bind, set ``upn_suffix`` instead of relying on the bind DN:

.. code-block:: yaml

   name: corp-ldap
   type: ldap
   ldap_url: ldaps://ldap.example.net/dc=example,dc=net
   upn_suffix: example.net
   unmanaged_user:
     name: ldap-template
     explicit_sites: []

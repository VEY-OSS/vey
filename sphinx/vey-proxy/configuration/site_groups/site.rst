.. _configuration_site:

****
Site
****

A site is one origin and optional ingress / egress TLS. The origin is one
address, or a weighted list of IP addresses.

Sites live in a :ref:`site group <configuration_site_group>` under
:ref:`static_sites <conf_site_group_static_sites>`. Match keys
(``exact_match``, ``suffix_match`` / ``child_match``, ``set_default``) belong
to the host-match wrapper; the keys below belong to the site itself.

This is not a :ref:`user site <configuration_auth_user_site>`. User sites are
per-user destination overrides on a forward-proxy user. A site here is an
origin selected by Host / SNI on a reverse-proxy server such as
``http_expose``, ``http_guard``, or ``tls_proxy``.

.. _conf_site_id:

id
--

**required**, **type**: :external+values:ref:`metric node name <conf_value_metric_node_name>`

Site ID. It must be unique inside the site group. Reloading the site group
reuses this site's runtime (stats, limiter) when the ID is unchanged. The ID
is exported as the ``site`` tag on :ref:`site metrics <metrics_site>`.

**alias**: ``name``

.. _conf_site_owner:

owner
-----

**optional**, **type**: :external+values:ref:`metric node name <conf_value_metric_node_name>`

The tenant this site belongs to. Reverse-proxy servers look this name up in
the :ref:`tenant_user_group <conf_site_group_tenant_user_group>` of the site
group that owns the site (the source group when this site is
:ref:`imported <conf_site_group_import>`) and attach the matching user as
the site tenant for the request. That tenant supplies rate limits, idle
limits, and egress overrides (connect, keepalive, path selection, resolve
strategy) that are then constrained by this site.

It is also exported as the ``user`` tag on :ref:`site metrics
<metrics_site>`. When unset, that tag is ``-`` and the request has no tenant.

If the name is set but ``tenant_user_group`` is unset, or the user is not
found in that group, the site is still served without a tenant.

If that tenant is later :ref:`blocked <conf_auth_user_block_and_delay>`,
new requests that resolve this site are forbidden at site entry. Requests
already in flight are not cancelled. This is unlike a blocked visitor,
which still terminates the current task.

**default**: not set, **alias**: ``tenant``

.. _conf_site_tags:

tags
----

**optional**, **type**: list of :external+values:ref:`metric node name <conf_value_metric_node_name>`, **alias**: tag

Labels on this site. Other site groups can
:ref:`import <conf_site_group_import>` it by listing any of these values.
A site with no tags cannot be imported.

**default**: empty

.. _conf_site_upstream:

upstream
--------

**required**, **type**: :external+values:ref:`upstream str <conf_value_upstream_str>` | seq

Target upstream. A string is one domain or IP address. The default port is
``80`` and may be omitted.

A sequence is a weighted list of IP sockets. Each element is a
:external+values:ref:`weighted sockaddr <conf_value_weighted_sockaddr>`.
Domain names, port ``0``, duplicate sockets, and a non-finite or negative
weight are rejected. Weight ``0`` is accepted and that address is not selected.

One address ignores ``upstream_pick_policy``. Each request, or each new origin
connection, selects once. HTTP/1 and HTTP/2 keepalive pools are kept per
socket, so a later request is not sent on a connection that was opened to a
different address.

Example:

.. code-block:: yaml

   upstream:
     - 10.0.0.1:8080
     - addr: 10.0.0.2:8080
       weight: 2

.. _conf_site_upstream_pick_policy:

upstream_pick_policy
--------------------

**optional**, **type**: :external+values:ref:`selective pick policy <conf_value_selective_pick_policy>`

Policy used when ``upstream`` is a list of IP addresses.

``serial`` selects the current heaviest address. ``round_robin`` spreads
picks through a smooth cycle. ``ketama``, ``rendezvous``, and ``jump_hash``
hash the client IP only. ``jump_hash`` does not use the weight magnitude;
a weight of ``0`` or less still drops that address. If every weight is ``0``
or less, selection fails.

``vey-proxy-ctl site-group <name> list-upstream <site-id>`` lists each address with its
config weight and current weight. ``vey-proxy-ctl site-group <name> set-upstream-weight
<site-id> <ip:port> <weight>`` changes the current weight and rebuilds
the pick table. Existing connections stay on the address they already use.
The new weight is not written back to the configuration file. A reload keeps
the current weight for addresses that are still configured. A process restart
returns to the configured weights. These commands apply to the site group that
is serving the site. An imported copy has its own weights.

**default**: round_robin

.. _conf_site_peer_health_check:

peer_health_check
-----------------

**optional**, **type**: map

Passive health check for this origin, in the same shape as nginx
``max_fails`` / ``fail_timeout``.

If this key is not set, health checking is off for this site's weighted
upstream list and for direct escapers that resolve this site. A matched
:ref:`user site <configuration_auth_user_site>` is not consulted while a site
context is present. ``proxy``, ``divert_tcp``, ``stack_http``,
``stack_https``, ``stack_socks5``, and ``stack_socks5s`` do not use this key.

Two places use the same limits:

* A weighted upstream IP list leaves an address out of the next pick after
  it reaches ``max_fails`` inside one ``fail_timeout`` window. If every
  positive-weight address is unavailable, the full list is used. A successful
  new connection to that socket clears its record. After ``fail_timeout`` the
  address is included in the next selection, without waiting for another
  connection result. A failure is recorded
  only when the dialed socket is that address and the error is a connection
  timeout, refusal, reset, or host unreachable. DNS failures, ACL rejects,
  local socket errors, TLS handshake failures, HTTP/2 handshake failures, and
  failures while connecting to an upstream proxy are not recorded. Reused
  keepalive connections are not recorded. These records stay on the site. Removing
  this key drops them on reload. Changing ``max_fails`` or ``fail_timeout``
  keeps them and applies the new limits. Runtime weights are left alone.
* ``direct_fixed`` and ``direct_float`` record TCP connect failures for the
  upstream domain on the escaper that opens the socket. Literal IP addresses
  are not recorded. Only a connection timeout, refusal, reset, or host
  unreachable is recorded. Local errors, such as running out of ports, are
  not. Unavailable addresses are tried last. Each direct escaper keeps its
  own records, because a failure through one egress path does not say the
  address is unreachable through another. Reloading the escaper keeps those
  records when its bind addresses stay the same, and drops them when the bind
  changes. ``direct_float`` keeps them across reload. Expired records are
  dropped even when that domain is not queried again. The table keeps at most
  the escaper's ``peer_health_max_domains`` (default 4096) and drops the least
  recently used domain when it is full.

``vey-proxy-ctl site-group <name> list-upstream-health <site-id>`` lists each
weighted address with its failure count, whether it is currently unavailable,
and the remaining milliseconds until it can be selected again. The last
column is ``-`` while the address is available. The command applies to the
site group that is serving the site, and only when this key is set on a
weighted IP list.

.. versionadded:: 1.15.3

* max_fails

  **optional**, **type**: u32

  Number of unsuccessful attempts inside one ``fail_timeout`` window before
  the address is treated as unavailable.

  **default**: 1, **min**: 1

* fail_timeout

  **optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

  The window in which failures are counted, and the time an unavailable
  address stays unavailable.

  **default**: 10s

.. _conf_site_tls_server:

tls_server
----------

**optional**, **type**: :external+values:ref:`openssl server config <conf_value_openssl_server_config>`

TLS server configuration for this site.

``http_expose`` and ``http_guard`` use this when TLS is enabled; if unset,
:ref:`global_tls_server <configuration_server_http_expose_global_tls_server>`
on ``http_expose`` or
:ref:`global_tls_server <configuration_server_http_guard_global_tls_server>`
on ``http_guard`` is used. On ``http_guard``, that fallback certificate
is HTTP/1 only; HTTP/2 requires this per-site key.

:ref:`tls_proxy <configuration_server_tls_proxy>` requires this key. Sites
without it are skipped by ``tls_proxy``; there is no server-level fallback
certificate.

**default**: not set

.. _conf_site_use_tenant_keyless:

use_tenant_keyless
------------------

**optional**, **type**: bool

Use the site tenant's :ref:`keyless <conf_auth_user_keyless>` client for this
site's OpenSSL external private keys. The tenant is the site
:ref:`owner <conf_site_owner>`.

``http_expose``, ``http_guard``, and ``tls_proxy`` read this switch. When it
is set and the tenant has a keyless client, that client handles the site
certificates. When the switch is unset, or the tenant has no keyless client,
the certificates follow the server ``use_keyless`` switch.

**default**: false

.. versionadded:: 1.15.4

.. _conf_site_tls_client:

tls_client
----------

**optional**, **type**: :external+values:ref:`openssl tls client config <conf_value_openssl_tls_client_config>`

TLS parameters used when connecting to the upstream over HTTPS.
An empty map enables the default client configuration.

This only selects the origin transport. ``http_expose`` and ``http_guard``
still log and count the request as ``HttpForward`` / ``http_forward``;
``HttpsForward`` / ``https_forward`` is the ``http_proxy`` ``https://``
forward type.

**default**: not set, which means plaintext HTTP to the upstream

.. _conf_site_tls_name:

tls_name
--------

**optional**, **type**: :external+values:ref:`tls name <conf_value_tls_name>`

SNI and certificate name used to verify the upstream.

If unset, the Host from the client request is used. ``tls_proxy`` uses the
client SNI. The upstream address is not used as the name.

**default**: not set

.. _conf_site_tls_inner_protocol:

tls_inner_protocol
------------------

**optional**, **type**: :external+values:ref:`maybe protocol <conf_value_dpi_maybe_protocol>`

Inner protocol after TLS termination, used as a DPI hint by
:ref:`tls_proxy <configuration_server_tls_proxy>` when that server has an
auditor. This is the protocol **inside** TLS; do not set ``https``.

``http_expose`` / ``http_guard`` ignore this key. ``tls_proxy`` ignores it when no
auditor is configured.

**default**: not set, inspect from the port map and the first bytes

.. _conf_site_tcp_sock_speed_limit:

tcp_sock_speed_limit
--------------------

**optional**, **type**: :external+values:ref:`tcp socket speed limit <conf_value_tcp_sock_speed_limit>`

Per-connection speed limit for this site. The effective limit is the smaller of
this value, the reverse-proxy server limit, and any attached tenant or visitor
user limit.

**default**: no extra limit

.. _conf_site_request_rate_limit:

request_rate_limit
------------------

**optional**, **type**: :external+values:ref:`rate limit quota <conf_value_rate_limit_quota>`

Rate limit for requests to this site. Exceeded requests increment
``site.forbidden.rate_limited``. Tenant and visitor rate limits increment
their own ``user.forbidden.rate_limited`` counters instead.

**default**: no limit, **alias**: request_limit_quota

.. _conf_site_request_max_alive:

request_max_alive
-----------------

**optional**, **type**: usize, **alias**: request_alive_max

Maximum number of concurrent requests for this site. Exceeded requests
increment ``site.forbidden.fully_loaded``. Tenant and visitor
``request_max_alive`` limits increment their own ``user.forbidden.fully_loaded``
counters instead.

**default**: no limit

.. _conf_site_task_idle_max_count:

task_idle_max_count
-------------------

**optional**, **type**: usize

The task is closed once the idle check reports ``IDLE`` this many times.

The effective count is the **minimum** of the values set on:

* tenant user
* this origin site
* visitor user

Layers that omit the key are skipped. The result overwrites the server
:ref:`task_idle_max_count <conf_server_common_task_idle_max_count>`.
If none of them set it, the server value is used.

The idle-check interval can only be configured at the server level,
see :ref:`server task_idle_check_interval <conf_server_common_task_idle_check_interval>`.

Idle checks do not cancel a blocked tenant. New requests for that site are
rejected at site entry instead; see
:ref:`block_and_delay <conf_auth_user_block_and_delay>`.

**default**: not set

.. _conf_site_tcp_connect:

tcp_connect
-----------

**optional**, **type**: :external+values:ref:`tcp connect <conf_value_tcp_connect>`

Origin-site TCP connect parameters. These apply to *direct* escapers and are
further constrained by escaper-level settings.

When a tenant user is present, the tenant value is limited to this site
value. A visitor user does not change origin connect
parameters.

**default**: not set

.. _conf_site_tcp_remote_keepalive:

tcp_remote_keepalive
--------------------

**optional**, **type**: :external+values:ref:`tcp keepalive <conf_value_tcp_keepalive>`

TCP keepalive for the remote TCP socket to this origin.

When a tenant user is present, the tenant keepalive is adjusted to this
site value. A visitor user does not change origin keepalive.

**default**: no keepalive set

.. _conf_site_tcp_remote_misc_opts:

tcp_remote_misc_opts
--------------------

**optional**, **type**: :external+values:ref:`tcp misc sock opts <conf_value_tcp_misc_sock_opts>`

Miscellaneous TCP socket options for the remote TCP socket to this origin.

When a tenant user is present, the tenant options are adjusted to this
site value. A visitor user does not change origin socket options.

**default**: not set

.. _conf_site_udp_remote_misc_opts:

udp_remote_misc_opts
--------------------

**optional**, **type**: :external+values:ref:`udp misc sock opts <conf_value_udp_misc_sock_opts>`

Miscellaneous UDP socket options for the remote UDP socket to this origin.

When a tenant user is present, the tenant options are adjusted to this
site value. A visitor user does not change origin socket options.

**default**: not set

.. _conf_site_resolve_strategy:

resolve_strategy
----------------

**optional**, **type**: :external+values:ref:`resolve strategy <conf_value_resolve_strategy>`

Custom resolve strategy for this origin, constrained by the strategy allowed
by the escaper.

If this site does not set it, the tenant user's strategy is used when
present. Visitor users are not consulted for origin resolve.

This site does not accept ``resolve_redirection``.

**default**: no custom resolve strategy is set

.. _conf_site_egress_path_id_map:

egress_path_id_map
------------------

**optional**, **type**: :ref:`string id <proto_egress_path_selection_string_id>` egress path value map

Per-escaper :ref:`string id <proto_egress_path_selection_string_id>` values for
this origin. Each map key is the target escaper name.

If this site does not set a path, the tenant user's
:ref:`egress_path_id_map <config_user_egress_path_id_map>` is used when
present. Visitor users are not consulted for origin path selection.

Example:

.. code-block:: yaml

   egress_path_id_map:
     direct-egress: hk-v4
     proxy-pool: corp-exit-2

.. _conf_site_egress_path_value_map:

egress_path_value_map
---------------------

**optional**, **type**: :ref:`json value <proto_egress_path_selection_json_value>` egress path value map

Per-escaper :ref:`json value <proto_egress_path_selection_json_value>` values
for this origin. Each map key is the target escaper name.

If this site does not set a path, the tenant user's
:ref:`egress_path_value_map <config_user_egress_path_value_map>` is used when
present.

Example:

.. code-block:: yaml

   egress_path_value_map:
     direct-float:
       ip: 203.0.113.11
       id: temp-egress

.. _conf_site_http:

http
----

**optional**, **type**: map

HTTP-only settings for this origin. ``http_expose`` / ``http_guard`` read this
map. :ref:`tls_proxy <configuration_server_tls_proxy>` ignores it, except
when an auditor intercepts HTTP after decrypt.

The key may be omitted. Unset keys inside the map use their field defaults.
The keys below belong to this map.

**default**: empty map (all fields at default)

Example:

.. code-block:: yaml

   http:
     rsp_header_recv_timeout: 8s
     forwarded_header_type: classic
     forwarded_trusted_from:
       - 10.0.0.0/8
     h1:
       connection_pool: {}
     h2:
       connection_pool: {}

.. _conf_site_http_rsp_header_recv_timeout:

rsp_header_recv_timeout
^^^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Custom HTTP response-header receive timeout for this origin.

This overwrites:

* tenant user :ref:`http_rsp_header_recv_timeout <conf_user_http_rsp_header_recv_timeout>`
* ``http_expose`` / ``http_guard`` :ref:`rsp_header_recv_timeout <configuration_server_http_expose>`
* auditor :ref:`h1 interception <conf_auditor_h1_interception>` / :ref:`h2 interception <conf_auditor_h2_interception>`

Lookup is ``site.http`` then tenant, then the server / auditor default.
A visitor user is not consulted when a site context is present.

**default**: not set

.. _conf_site_http_forwarded_header_type:

forwarded_header_type
^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`http forwarded header type <conf_value_http_forwarded_header_type>`

How originating-client identity is written on origin requests.

``http_expose`` / ``http_guard`` append this hop from ``cc_info``
(and this hop's scheme / Host). The inbound headers of this type
(``X-Forwarded-*`` or ``Forwarded``) are left in place only when
``cc_info.client_ip`` (PROXY protocol peer when that listen is enabled)
is in :ref:`forwarded_trusted_from <conf_site_http_forwarded_trusted_from>`;
otherwise they are dropped before this hop is appended. The other form
is left unchanged. ``disable`` neither drops inbound headers nor appends
this hop.

**default**: classic, which means *X-Forwarded-\** headers will be appended

.. _conf_site_http_forwarded_trusted_from:

forwarded_trusted_from
^^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: list of :external+values:ref:`ip network str <conf_value_ip_network_str>`

Immediate client addresses allowed to keep inbound ``Forwarded`` /
``X-Forwarded-*`` headers.

When ``cc_info.client_ip`` (PROXY protocol peer when that listen is
enabled) matches this list, inbound headers of the configured
:ref:`forwarded_header_type <conf_site_http_forwarded_header_type>` are
kept and this hop is appended. Otherwise that form is dropped and this
hop is appended. The other form is not touched. ``disable`` does not
consult this list.

Alias: ``x_forwarded_for_trusted``.

This list is not used as a request ACL.

**default**: empty (inbound forwarded headers are discarded)

.. _conf_site_http_h1:

h1
^^

**optional**, **type**: map

HTTP/1-only settings for this origin.

.. _conf_site_http_h1_upstream_keepalive:

upstream_keepalive
""""""""""""""""""

**optional**, **type**: :external+values:ref:`http keepalive <conf_value_http_keepalive>`

Whether idle HTTP/1 origin connections for this site may be reused, and
the maximum idle age when taking one from the site pool or the
per-pipeline forward-context slot.

When ``enable`` is false, idle origin connections are not saved and not
reused. ``http_expose`` and ``http_guard`` both read this site setting;
there is no server-level override.

When a :ref:`connection pool <conf_site_http_h1_connection_pool>` is
configured, checkout idle age is the minimum of this ``idle_expire`` and
the pool ``idle_timeout``.

**default**: enabled, idle expire 60s

.. _conf_site_http_h1_connection_pool:

connection_pool
"""""""""""""""

**optional**, **type**: :external+values:ref:`connection pool <conf_value_connection_pool_config>`

HTTP/1 origin idle-connection pool for this site.

When set, idle HTTP/1 origin connections return to this site's pool and
are shared across client pipelines **on the same worker**. Each unaided
worker is a current-thread runtime: the pool keeps a separate idle lane
per worker so get/save never block another worker, and the origin
connection plus its EOF poller stay on the runtime that opened them.
The next request for the same site on that worker prefers a pooled idle
connection before the per-pipeline forward-context slot when the
server's configured escaper and the upstream socket match. A domain
upstream shares one socket bucket. Each address in a weighted IP list
has its own. Servers that share a site group can reuse idle connections
for the same escaper and socket. An empty map (``{}``) enables the pool
with default limits.

``max_idle_count`` is split across workers (at least one idle slot per
worker). That limit applies separately to each escaper and upstream socket.

When omitted, idle connections return to the forward context (one
keepalive slot per client pipeline), which is the previous behaviour.

Checkout still honours this site's
:ref:`upstream_keepalive <conf_site_http_h1_upstream_keepalive>`.

``max_idle_count``, ``idle_timeout``, and ``check_interval`` apply.
``min_idle_count`` is ignored: origin connections are created on demand,
not warmed up. Each escaper and upstream socket sweeps out expired idle
connections every ``check_interval``, so they close while that bucket is
idle. ``check_interval`` of ``0`` disables the sweep.

``http_proxy`` (SWG) does not use this pool.

**default**: not set

.. _conf_site_http_h2:

h2
^^

**optional**, **type**: map

HTTP/2-only settings for this origin. Omitted ``h2`` still uses a default
origin multiplex pool: HTTP/2 streams are not bound 1:1 to client connections.

.. _conf_site_http_h2_connection_pool:

connection_pool
"""""""""""""""

**optional**, **type**: :external+values:ref:`connection pool <conf_value_connection_pool_config>`

HTTP/2 origin multiplex pool for this site. Checkout takes a connection
out and calls ready. A ready connection goes back to the front of the pool
and is handed to the request, so the next checkout uses another connection.
A connection that is not ready is closed. Selection matches the HTTP/1
pool: same worker, server-configured escaper, and upstream socket.

``max_idle_count`` is split across workers (at least one idle slot per
worker). That limit applies separately to each escaper and upstream socket.
``idle_timeout`` and ``check_interval`` apply the same way as the HTTP/1
pool. Each bucket sweeps out expired connections every ``check_interval``,
so they close while that bucket is idle. ``min_idle_count`` is ignored.
``check_interval`` of ``0`` disables the sweep.

**default**: default connection pool limits

.. _conf_site_http_h2_ping_interval:

ping_interval
"""""""""""""

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Interval for origin HTTP/2 PING on ``http_guard``. ``0`` disables PING.

A PING that fails, or whose ACK does not arrive within
:ref:`ping_timeout <conf_site_http_h2_ping_timeout>`, closes the origin
connection. The pool will not check that connection out again.

**default**: 60s

.. _conf_site_http_h2_ping_timeout:

ping_timeout
""""""""""""

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Time to wait for each origin HTTP/2 PING ACK on ``http_guard``.

**default**: 1s

.. _conf_site_http_h2_force_upstream:

force_upstream
""""""""""""""

**optional**, **type**: bool

Force HTTP/2 when an ``http_guard`` HTTP/2 task connects to this origin.

A TLS origin offers ALPN ``h2`` only. A plaintext origin uses HTTP/2
cleartext (h2c). Idle HTTP/1 origin connections are not checked out.

When false, a TLS origin offers ALPN ``h2`` then ``http/1.1``, and a
plaintext origin uses HTTP/1.1.

RFC 8441 WebSocket always uses origin HTTP/2, with or without this key.

**default**: false

.. versionadded:: 1.15.1

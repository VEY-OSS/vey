.. _configuration_server_http_guard:

http_guard
==========

This server is the public-edge HTTP reverse proxy. Incoming TCP is inspected
before any site lookup: HTTP/1.x is accepted, and HTTP/2 is accepted only over
TLS with ALPN ``h2`` and a matching SNI site. TLS is detected automatically
(including TLCP). Other protocols, including plaintext HTTP/2 (H2C), are dropped.

TLS connections match SNI and later ``Host`` against sites that have
``tls_server``. Matching is exact host then suffix; the site group's
``set_default`` site is not used. An unmatched name is rejected here and is
not forwarded to another origin. HTTP/2 requires SNI to select the site used
for connection rate and speed limits. That SNI site is pinned for the rest
of the connection: a later ``Host`` that maps to a different site is answered
with ``421 Misdirected Request`` and the connection is closed. HTTP/2 also
rejects a ``Host`` that does not match ``:authority`` (after scheme-based
normalization, RFC 9113) with ``409 Conflict``, the same status HTTP/1 uses
for unmatched ``Host`` and request-target. Plaintext HTTP/1 connections
match ``Host`` against the HTTP host table. After a TLS handshake, ``Host``
still uses the TLS-capable table.

It then forwards requests to that site's origin. Whether the origin hop uses
TLS is decided by site :ref:`tls_client <conf_site_tls_client>`. The forward
task type is always ``HttpForward`` (or ``H2Forward`` / ``Websocket``); it is
not ``HttpsForward``, which is the ``http_proxy`` ``https://`` request type.
An ordinary HTTP/2 stream may use an HTTP/1 or HTTP/2 origin. RFC 8441
WebSocket stays on origin HTTP/2. gRPC is not supported. There is no visitor
authentication; tenant identity comes from ``site.owner`` plus the group's
``tenant_user_group``. A blocked tenant is rejected when a new request is
accepted for that site; the current request is not cancelled if the tenant
is blocked after it has already started. See
:ref:`block_and_delay <conf_auth_user_block_and_delay>`.

This is the counterpart of :ref:`http_expose <configuration_server_http_expose>`
(internal reverse proxy with optional visitor auth and no auditor).

HTTP/1 request-target may be origin-form, or an absolute-form whose scheme is
``http`` or ``https``. Other schemes are rejected. An ``https://`` request-target
is still :ref:`HttpForward <log_task_http_forward>` and does not require the
client connection to be TLS.

It supports:

* HTTP/1.0 and HTTP/1.1
* HTTP/2 over TLS (ALPN ``h2``) with a matching SNI site, including RFC 8441
  WebSocket (extended ``CONNECT`` with ``:protocol = websocket``)
* HTTP/1 WebSocket upgrades (``Upgrade: websocket``)
* optional ICAP via :ref:`auditor <conf_server_common_auditor>` (REQMOD / RESPMOD)

HTTP/1 tasks log as :ref:`HttpForward <log_task_http_forward>`. Each HTTP/2
client connection logs as :ref:`H2Connection <log_task_h2_connection>`.
Each accepted HTTP/2 stream first logs as :ref:`H2Stream <log_task_h2_stream>`
(a dispatch error, or the child task it created). Ordinary streams then log
as :ref:`H2Forward <log_task_h2_forward>` and include ``connection_id``
pointing at that connection. HTTP/1 ``Upgrade: websocket`` and HTTP/2
``CONNECT`` with ``:protocol = websocket`` both log as
:ref:`Websocket <log_task_websocket>`; HTTP/2 websocket tasks also include
``connection_id``.

Standard ``CONNECT`` (no ``:protocol``) and extended ``CONNECT`` with any
other ``:protocol`` are rejected; they are not Websocket or H2Forward tasks.
HTTP/3 is not enabled.

.. versionadded:: 1.15.0

The following common keys are supported:

* :ref:`escaper <conf_server_common_escaper>`
* :ref:`auditor <conf_server_common_auditor>`
* :ref:`shared_logger <conf_server_common_shared_logger>`
* :ref:`listen_in_worker <conf_server_common_listen_in_worker>`
* :ref:`tls ticketer <conf_server_common_tls_ticketer>`
* :ref:`use_keyless <conf_server_common_use_keyless>`
* :ref:`tcp_sock_speed_limit <conf_server_common_tcp_sock_speed_limit>`
* :ref:`ingress_network_filter <conf_server_common_ingress_network_filter>`
* :ref:`tcp_copy_buffer_size <conf_server_common_tcp_copy_buffer_size>`
* :ref:`tcp_copy_yield_size <conf_server_common_tcp_copy_yield_size>`
* :ref:`tcp_misc_opts <conf_server_common_tcp_misc_opts>`
* :ref:`task_idle_check_interval <conf_server_common_task_idle_check_interval>`
* :ref:`task_idle_max_count <conf_server_common_task_idle_max_count>`
* :ref:`flush_task_log_on_created <conf_server_common_flush_task_log_on_created>`
* :ref:`flush_task_log_on_connected <conf_server_common_flush_task_log_on_connected>`
* :ref:`task_log_flush_interval <conf_server_common_task_log_flush_interval>`
* :ref:`extra_metrics_tags <conf_server_common_extra_metrics_tags>`
* :ref:`site_group <config_server_http_guard_site_group>`

``user_group`` is rejected. Do not configure visitor authentication on this
server.

listen
------

**optional**, **type**: :external+values:ref:`tcp listen <conf_value_tcp_listen>`

Listening configuration for this server.

When this key is omitted, the server does not bind a local listening socket.
It still goes online and can receive connections forwarded from another local
server, such as :ref:`plain_tcp_port <configuration_server_plain_tcp_port>`,
:ref:`plain_tls_port <configuration_server_plain_tls_port>`, or
:ref:`usual_tls_port <configuration_server_usual_tls_port>`.

The instance count setting will be ignored if *listen_in_worker* is correctly enabled.

**default**: not set

.. _config_server_http_guard_server_id:

server_id
---------

**optional**, **type**: :external+values:ref:`http server id <conf_value_http_server_id>`

Server ID. If set, the value is used in the ``Via`` header added to requests
and as the RFC 9209 ``Proxy-Status`` identifier on locally generated error
responses. If unset, those error responses use ``vey-proxy`` as the identifier.

HTTP errors generated during ICAP adaptation use the auditor
:ref:`server_id <conf_auditor_server_id>`, not this value.

See :ref:`protocol_client_proxy_status`.

**default**: not set

.. _config_server_http_guard_no_proxy_status:

no_proxy_status
---------------

**optional**, **type**: bool

If set to ``true``, locally generated HTTP error responses do not include an
RFC 9209 ``Proxy-Status`` header.

**default**: false

req_header_recv_timeout
-----------------------

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Maximum time to wait for the full request header after the client connection
becomes readable.

**default**: 30s

rsp_header_recv_timeout
-----------------------

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Maximum time to wait after the full request is sent and before the full
response header is received.

**default**: 60s

req_header_max_size
-------------------

**optional**, **type**: :external+values:ref:`humanize usize <conf_value_humanize_usize>`

Maximum request-header size.

**default**: 64KiB

rsp_header_max_size
-------------------

**optional**, **type**: :external+values:ref:`humanize usize <conf_value_humanize_usize>`

Maximum response-header size.

**default**: 64KiB

.. _config_server_http_guard_log_uri_max_chars:

log_uri_max_chars
-----------------

**optional**, **type**: usize

Maximum number of URI characters recorded in logs.

A tenant user ``log_uri_max_chars`` value overwrites this when the site has an
owner.

**default**: 1024

no_early_error_reply
--------------------

**optional**, **type**: bool

If set to ``true``, protocol-parse errors close the connection without writing
an HTTP error response.

**default**: false

h1
--

**optional**, **type**: map

HTTP/1-only settings.

Origin HTTP/1 keepalive is configured on the site
(:ref:`http.h1.upstream_keepalive <conf_site_http_h1_upstream_keepalive>`).

pipeline_size
^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`nonzero usize <conf_value_nonzero_usize>`

Pipeline depth for HTTP/1.0 and HTTP/1.1.

**default**: 10

.. note::

  We only pipeline requests with no body. WebSocket upgrades take the client
  reader for the rest of the connection.

pipeline_read_idle_timeout
^^^^^^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Idle timeout for client-side idle HTTP connections.

**default**: 5min

body_line_max_length
^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: int

Maximum line length for lines in the HTTP body, such as trailer fields and
chunk-size lines.

**default**: 8192

h2
--

**optional**, **type**: map

HTTP/2-only settings. HTTP/2 is TLS-only: the client must send SNI that
matches a site by exact or suffix rule. Connections without SNI, or whose
SNI does not match a site, are not served as HTTP/2. The site group's
``set_default`` site is not used. Plaintext HTTP/2 (H2C) is not supported.

HTTP/2 is offered only by a site's own
:ref:`tls_server <conf_site_tls_server>` (ALPN includes ``h2``).
:ref:`global_tls_server <configuration_server_http_guard_global_tls_server>`
is HTTP/1 only.

Connection speed limits use the smaller of this server, the SNI site, and
the site tenant (``tcp_sock_speed_limit`` plus tenant
``tcp_all_upload_speed_limit`` / ``tcp_all_download_speed_limit``).

An ordinary stream checks out a pooled origin HTTP/2 connection, then a
pooled origin HTTP/1 connection, then opens a new one. A TLS origin offers
ALPN ``h2`` and ``http/1.1``. The negotiated protocol selects the hop, and
an HTTP/1 origin carries that stream as HTTP/1.1. A plaintext origin uses
HTTP/1.1. Site
:ref:`http.h2.force_upstream <conf_site_http_h2_force_upstream>` skips the
HTTP/1 checkout and speaks only HTTP/2: TLS offers ALPN ``h2``, and a
plaintext origin uses h2c. The site
:ref:`http.h2.connection_pool <conf_site_http_h2_connection_pool>` holds
origin HTTP/2 connections. Origin PING uses the site
:ref:`ping_interval <conf_site_http_h2_ping_interval>` and
:ref:`ping_timeout <conf_site_http_h2_ping_timeout>`.

RFC 8441 WebSocket uses origin HTTP/2 only (ALPN ``h2``, or plaintext HTTP/2).

The request body is copied while origin response headers are read, with or
without ICAP REQMOD. A final response header ends the remaining upload, and
that response is forwarded. If the request body finishes first, the final
response is read afterward. Informational ``100``, ``102``, and ``103``
responses leave the upload running. A ``Content-Type: application/grpc``
request uses this same forward, so the request body stops at the final
response header.

max_header_list_size
^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize u32 <conf_value_humanize_u32>`

Maximum HTTP/2 header list size.

**default**: 64KiB

max_concurrent_streams
^^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: u32

Maximum concurrent streams initiated by the client.

**default**: 128

max_frame_size
^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize u32 <conf_value_humanize_u32>`

Maximum HTTP/2 frame size.

**default**: 256KiB

stream_window_size
^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize u32 <conf_value_humanize_u32>`

Initial stream window size.

**default**: 1MiB

connection_window_size
^^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize u32 <conf_value_humanize_u32>`

Connection window size.

**default**: 2MiB

max_send_buffer_size
^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize usize <conf_value_humanize_usize>`

Maximum send buffer size per stream.

**default**: 8MiB

upstream_handshake_timeout
^^^^^^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Timeout for the origin HTTP/2 handshake.

**default**: 10s

upstream_stream_open_timeout
^^^^^^^^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Timeout to open a stream on a pooled origin HTTP/2 connection.

**default**: 10s

client_handshake_timeout
^^^^^^^^^^^^^^^^^^^^^^^^

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Timeout for the client HTTP/2 handshake.

**default**: 4s

.. _configuration_server_http_guard_global_tls_server:

global_tls_server
-----------------

**optional**, **type**: :external+values:ref:`openssl server config <conf_value_openssl_server_config>`

Global TLS server configuration used when there is no exact/suffix SNI
match, or when the matched site does not set its own TLS server
configuration. This certificate is **HTTP/1 only** (ALPN ``http/1.1`` /
``http/1.0``). HTTP/2 requires the site's own
:ref:`tls_server <conf_site_tls_server>`. The site group's ``set_default``
site is not used as a fallback certificate.

See site :ref:`tls_server <conf_site_tls_server>`.

**default**: not set

client_hello_recv_timeout
-------------------------

**optional**, **type**: :external+values:ref:`humanize duration <conf_value_humanize_duration>`

Timeout for receiving the complete TLS ClientHello message.

**default**: 1s

.. _config_server_http_guard_site_group:

site_group
----------

**required**, **type**: :external+values:ref:`metric node name <conf_value_metric_node_name>`

Name of the :ref:`site group <configuration_site_group>` that provides Host /
SNI matching and per-site upstream settings.

Matching is exact host then suffix. ``set_default`` is ignored: an unmatched
name is rejected locally and is not forwarded to a default origin.

If the referenced group does not exist, an empty group is used and no site
matches.

**default**: not set

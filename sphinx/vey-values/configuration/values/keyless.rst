.. _configure_keyless_value_types:

*******
Keyless
*******

.. availability::

   - ``vey-proxy``: available since ``1.15.4``
   - ``vey-gateway``: available since ``0.4.1``
   - ``vey-keyless``: not currently used
   - ``vey-statsd``: not currently used
   - ``vey-iploc``: not currently used
   - ``vey-dcgen``: not currently used

.. _conf_value_keyless_client:

keyless client
==============

**yaml value**: :ref:`upstream str <conf_value_upstream_str>` | map

Cloudflare Keyless client.

A string is one upstream address. An omitted port becomes ``2407``.

A map accepts the following fields. The JSON form accepts the same fields
except ``unix_socket``.

* addr

  **required**, **type**: :ref:`upstream str <conf_value_upstream_str>` | seq

  **alias**: address, peer, addrs, addresses, peers

  One upstream address, or a list of addresses. An omitted port becomes
  ``2407``.

  This field may be omitted when ``unix_socket`` is set.

* unix_socket

  **optional**, **type**: :ref:`absolute path <conf_value_absolute_path>`

  **alias**: use_unix_socket

  Connect through a Unix socket. Unix only. The JSON form does not accept
  this key.

  When this is set and no peer address is set, ``tls_name`` is required if
  ``tls_client`` is set.

* tls_client

  **optional**, **type**: :ref:`openssl tls client config <conf_value_openssl_tls_client_config>`

  **alias**: tls

  OpenSSL client config for the keyless connection.

  **default**: not set

* tls_name

  **optional**, **type**: :ref:`host <conf_value_host>`

  TLS server name.

  **default**: not set

* tcp_keepalive

  **optional**, **type**: :ref:`tcp keepalive <conf_value_tcp_keepalive>`

  TCP keepalive for the keyless connection.

  **default**: enabled

* connect_timeout

  **optional**, **type**: :ref:`humanize duration <conf_value_humanize_duration>`

  **alias**: tcp_connect_timeout

  Timeout for establishing a connection. The value must be greater than 0.

  **default**: 5s

* request_timeout

  **optional**, **type**: :ref:`humanize duration <conf_value_humanize_duration>`

  Timeout covering queueing and the server response. The value must be
  greater than 0.

  **default**: 4s

* response_timeout

  **optional**, **type**: :ref:`humanize duration <conf_value_humanize_duration>`

  **alias**: response_recv_timeout

  Timeout for receiving a response on a connection.

  **default**: 4s

* request_buffer_size

  **optional**, **type**: usize

  Queue capacity for requests waiting to be sent. The value must be greater
  than 0.

  **default**: 128

* connection_pool

  **optional**, **type**: :ref:`connection pool config <conf_value_connection_pool_config>`

  **alias**: pool

  Idle connection pool. ``max_idle_count`` must be greater than 0, and
  ``min_idle_count`` must not exceed it.

  **default**: ``max_idle_count`` 128, ``min_idle_count`` 0. ``check_interval``
  and ``idle_timeout`` keep the connection pool defaults.

* max_request_count

  **optional**, **type**: usize

  **alias**: connection_max_request_count

  Maximum number of requests on one connection before it is rotated. ``0``
  means unlimited.

  **default**: 4000

* max_alive_time

  **optional**, **type**: :ref:`humanize duration <conf_value_humanize_duration>`

  **alias**: connection_alive_time, connection_max_alive_time

  Maximum lifetime of one connection before it is rotated. ``0`` means
  unlimited.

  **default**: 1h

* max_concurrent_requests

  **optional**, **type**: usize

  Maximum number of in-flight requests on one connection. ``0`` means
  unlimited. ``1`` is a simplex connection.

  **default**: 0

* graceful_close_wait

  **optional**, **type**: :ref:`humanize duration <conf_value_humanize_duration>`

  How long to wait before closing connections that are being replaced or shut
  down.

  **default**: 10s

* wait_new_channel

  **optional**, **type**: bool

  Whether a request waits for a new connection when none is idle.

  **default**: true

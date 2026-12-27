# Changes

## [4.11.0] - 2026-12-28

* Keep reading frames during write backpressure (RFC 9113 §5.2.2). Before, a
  connection stalled when both endpoints reached their write backpressure limit
  at the same time. Reading stops once headers and replies add as much output as
  `IoConfig::set_write_backpressure()`, at least 64 KiB

* Do not close a connection because its peer reads slowly. A keep-alive `PING`
  waits behind queued output, so its answer could miss
  `ServiceConfig::set_ping_timeout()`. The connection is now closed only if the
  peer also sent no frame and read no queued output since the last check

* Close a connection if the peer does not answer a `PING` or acknowledge
  `SETTINGS` (RFC 9113 §6.5.3) while a handler runs. Before, the timeout was
  ignored and never checked again

* Do not time out these answers while the connection start waits for the publish
  or control service to be ready, because they are not read then

* Stop reading frames while too many publish calls of a connection wait: twice the
  stream limit, at least 8,192 and at most 32,768. Since 4.10.0 a client could panic
  the worker with about 65,536 one-byte `DATA` frames if the publish service was
  slow or limited

* Repeat the keep-alive `PING` while frames are not read, so a closed connection is
  noticed

* Fail all requests that wait for a pool connection when it cannot be opened. Before,
  they failed one after another, each after its own `ClientBuilder::connect_timeout()`

* Use a ready connection while the pool has fewer than `ClientBuilder::minconn()`
  connections, and open the missing ones in the background. Before, requests failed if
  another connection could not be opened

* Keep at most 16 unread interim (`1xx`) responses per client stream and drop the
  oldest, clients may ignore them (RFC 9110 §15.2). Before, a server could exhaust the
  client's memory while the response was not read

* Keep returning connection window to the peer while unread streams hold most of it
  (RFC 9113 §6.9). Before, 49 unread streams could stall all other streams of a
  connection with the default windows

* Grow the default stream receive window from 65,535 up to 1,048,560 bytes while the
  application keeps up with the peer. Before, a stream received at most 64 KiB per
  round trip. A size set with `ServiceConfig::set_initial_window_size()` stays fixed

* Close the connection with `FRAME_SIZE_ERROR` if a `DATA` or `HEADERS` frame is too
  short for its pad length or priority fields (RFC 9113 §4.2). Before, the code was
  `PROTOCOL_ERROR`

* Serve requests that are on their way when a server shuts down gracefully (RFC 9113
  §6.8). It asks the client to stop opening streams and refuses new ones after a round
  trip, or after two seconds if the client does not answer. Before, requests sent up to
  a round trip before the shutdown could fail

* Do not process requests received after a connection or publish service error
  (RFC 9113 §6.8). Before, handlers could run for streams above the last ID of the sent
  `GOAWAY`, so a client that retried these requests ran them more than once

* Do not count refused streams toward the rapid-reset limit until the client has
  acknowledged `SETTINGS`, because it does not know the stream limit yet. Before, a burst
  of requests on a new connection could close it with `ENHANCE_YOUR_CALM`

* Reset only the stream of a request, response or trailers with an invalid field name
  or value, or an unknown pseudo-header (RFC 9113 §8.1.1). Before, the connection was
  closed and all its requests failed

## [4.10.1] - 2026-12-24

* Accept frames up to `ServiceConfig::set_max_frame_size()` from the start of the
  connection. Before, a frame above 16 KiB received together with the `SETTINGS`
  acknowledgment closed the connection with `FRAME_SIZE_ERROR`, although
  RFC 9113 §6.5.3 allows it

* Report why a connection was closed with `IoRef::set_close_reason()`: `Shutdown`
  for a graceful shutdown, `Decoder` for a connection error, `Service` for a
  failed service call. Before, all were counted as `PeerGone`

## [4.10.0] - 2026-12-21

* Send the final response `HEADERS` or empty `DATA` frame of the last stream
  before a graceful disconnect closes the connection. Before, the frame was
  dropped and the peer never saw the end of the response

* Pass the wake of a released stream slot on to the next waiter when
  `SimpleClient::ready()` does not use it. Before, a request queued behind a
  `ready()` call could wait forever

* Wake every queued pool request that can proceed when the peer raises its
  stream limit, and wake queued requests when a pool connection is closed
  locally. Before, these requests waited until another stream ended

* Remove the queued wake of a dropped `SimpleClient::send()` or `ready()` call
  waiting for a stream slot. Before, each dropped call kept an entry until a
  stream was released, so retries on a full connection grew memory

* Keep reading frames while service calls are in flight. Before, calls waiting
  for send capacity could fill the in-flight limit and stop the connection from
  reading the `WINDOW_UPDATE` that frees them. Deprecate
  `ServiceConfig::set_max_inflight_messages()`, it has no effect

* Do not publish empty `DATA` frames that do not end the stream

* Do not open a reserved stream past a stream limit the peer lowered after the
  reservation. `StreamReservation::send()` fails with
  `LocalReset(REFUSED_STREAM)` instead, and the request can be retried with
  `SimpleClient::send()`

* Fail new requests and requests waiting for a stream with `Disconnected` as
  soon as the connection starts closing. Before, after
  `SimpleClient::force_close()` or a lost peer, the client stayed ready and
  opened streams whose headers were never sent

* Keep `None` final for a client `RecvStream`. Before, a connection failure
  after the response completed, while the request body was still open, made a
  later `recv()` return `Disconnect`

* Do not raise the last stream ID in a `GOAWAY` frame sent after a graceful
  `GOAWAY`. Before, streams the peer opened during shutdown were counted, which
  violates RFC 9113 and makes strict clients fail with a protocol error

* Close the connection with `GOAWAY` `ENHANCE_YOUR_CALM` after 10 consecutive
  empty `DATA` frames that do not end their stream. Such frames are no longer
  passed to the service, so its own limit could not see them

* Do not copy the next payload page when a `DATA` frame ends exactly at a page
  boundary

* Treat `204` and `304` responses like responses to `HEAD`: ignore
  `content-length` and reset the stream on body data. Before, a `304` with
  `content-length` ended by an empty `DATA` frame failed, a `204` with
  `content-length` was rejected, and a body was passed to the caller

* Release the task waker of an abandoned `send_capacity()` wait. Before, the
  stream kept it until its send side closed

* Keep encoded frames within the peer's maximum frame size: count the pad
  length octet of a padded `DATA` frame, and truncate `GOAWAY` debug data

* Reject a header value that starts or ends with SP or HTAB as malformed, with
  a `PROTOCOL_ERROR` reset of the stream (RFC 9113 §8.2.1)

* Trim leading and trailing SP and HTAB from sent header values, a peer must
  reject them (RFC 9113 §8.2.1)

* `send_response` and `send_response_shared` panic on an informational status,
  which cannot be a final response (RFC 9113 §8.1)

* Remove closed and expired pool connections in one pass, and prune cancelled
  pool waiters once they are as many as live ones instead of on each
  cancellation. Before, both cost time proportional to the square of their
  count

* Reject a peer whose first frame has an unknown type with a `PROTOCOL_ERROR`
  invalid preface error. Before, the frame was skipped and the next frame was
  checked as the first one (RFC 9113 §3.4)

* Forget a reset stream once the reset stream duration has elapsed. Before, it
  was only forgotten when another stream was reset, so its late frames were
  still ignored

* Do not adjust the send window of a stream that sent `END_STREAM` when the
  peer changes `SETTINGS_INITIAL_WINDOW_SIZE`. Before, the change could
  overflow it and fail the connection (RFC 9113 §6.9.2)

* Apply repeated values of a setting in one SETTINGS frame in order. Before,
  only the last value was used, so an earlier smaller header table size, a
  window overflow or a server's `SETTINGS_ENABLE_PUSH=1` was missed
  (RFC 9113 §6.5.3)

* Start a graceful disconnect once a client connection uses its last stream
  ID, so pools replace it. Before, the last ID was never used and the
  connection stayed ready while every request failed with
  `OverflowedStreamId` (RFC 9113 §5.1.1)

## [4.9.0] - 2026-12-18

* Update `ntex-bytes` to 1.18 and use `SpareWriter`, `PageWriter`, and
  `BytePages::put_slices` for HPACK/Huffman and HTTP/2 frame encoding
  (`HEADERS`/`CONTINUATION`, `DATA`, `SETTINGS`, `GOAWAY`, `PING`,
  `RST_STREAM`, `WINDOW_UPDATE`). Cached shared header blocks are written
  directly into `BytePages` without copying through the thread-local header
  buffer

## [4.8.0] - 2026-12-16

* Drop a pending publish handler once the connection is closed, even if the
  dispatcher has not failed the stream yet. Before, a close raced with the
  dispatcher could keep the handler alive until the worker stopped

* Wake the next stream waiting for connection send capacity when a stream that
  got capacity from `send_capacity()` sends no data and ends with an empty
  end of stream, trailers or a reset. Before, the waiting stream stalled until
  its capacity timeout, or indefinitely without one

* Keep waiting in the pool's `Client::ready()` without waking the next waiter
  when a capacity notification arrives but another request has already taken
  the capacity. Before, two waiters on a busy pool woke each other in a loop,
  using a full CPU until a stream was released

* Do not count closed, disconnecting or expired connections in the pool's
  `Client::is_ready()`, `client()` replaces them. Before, a busy connection
  that received `GOAWAY` kept `ready()` waiting until its streams finished

* Reject a request whose `:authority`, `:scheme`, `:path` or `:protocol` value
  has a control character, space or DEL as malformed, with a `PROTOCOL_ERROR`
  reset of the stream (RFC 9113 §8.2.1, §8.3.1). This also applies to values
  from the HPACK dynamic table. Before, any UTF-8 value was accepted, so CR or
  LF could reach the request URI and authority. Values are checked once when
  they are decoded, and visible ASCII values no longer need a separate UTF-8
  check

* Reject a `content-length` that is empty, or repeated with different values,
  as malformed, with a `PROTOCOL_ERROR` reset of the stream (RFC 9113 §8.1.1,
  RFC 9110 §8.6). Repeated fields with the same value are accepted. Before, an
  empty value counted as 0 and only the first of repeated fields was checked,
  so the others could reach the application

* A maximum of 0 continuation frames, set with
  `set_max_header_continuation_frames()` or
  `Codec::set_max_header_continuations()`, now rejects any CONTINUATION frame,
  as documented; use `usize::MAX` for no count limit. Before, 0 turned the
  count off, so a peer could send empty CONTINUATION frames without end,
  because they do not grow the header block

* Treat an invalid HEADERS frame on a client stream that is not open yet as a
  connection error, without a reset of the idle stream (RFC 9113 §5.1, §6.4).
  Ignore invalid HEADERS for a stream the server already reset, like valid
  ones (RFC 9113 §5.1). Keep a stream that is reset on its first HEADERS
  frame, or refused, for late frames only if that frame has no END_STREAM.
  After END_STREAM, later HEADERS are a connection error and DATA gets a
  `STREAM_CLOSED` reset (RFC 9113 §5.1). Before, the client reset the idle
  stream, invalid trailers after a reset closed the connection, and any later
  frame on such a stream was ignored, even after END_STREAM

* Refill a stream receive window only up to the default 65,535 bytes until the
  peer acknowledges the local settings, since the acknowledgment grants the
  configured increase. Before, consuming data on such a stream refilled its
  window to the configured size, so with `set_initial_window_size()` above
  65,535 the peer could send almost twice the configured window, and a window
  above 1,073,774,591 overflowed and reset the stream

* Deduct the final DATA frame of a stream from the send windows before closing
  the stream. Before, when the peer had already ended its side, closing passed
  the capacity used by that frame to queued streams, so a woken stream found no
  capacity and moved to the back of the queue

* Reserve the connection send capacity claimed by a stream woken from the send
  queue until the stream runs, `available_send_capacity()` of other streams no
  longer includes it. Before, a stream that was not queued could send it first,
  and the woken stream moved to the back of the queue, so new streams could
  hold queued ones back. A queued stream whose capacity timeout expires while
  all capacity is claimed revokes the claims and claims the capacity, since a
  stream that stopped polling `poll_send_capacity()` keeps its claim

* Never send a `WINDOW_UPDATE` with a zero increment, which the peer must treat
  as a `PROTOCOL_ERROR` (RFC 9113 §6.9). Before, with
  `set_initial_window_size()` below 3 or `set_initial_connection_window_size()`
  from 1 to 3, the update threshold was 0, so the settings acknowledgment or
  consumed data that left nothing to reclaim sent a zero increment, and the
  peer reset the stream or closed the connection

* Accept an empty DATA frame with END_STREAM while the stream receive window is
  negative (RFC 9113 §6.9.1). Before, when the settings acknowledgment shrank
  the window of a stream with unconsumed data, such as with
  `set_initial_window_size()` below 65,535, the stream was reset with
  `FLOW_CONTROL_ERROR` instead of ending

* Do not send a stream `WINDOW_UPDATE` for the padding of a DATA frame with
  END_STREAM, or for a DATA frame rejected by the stream, such as one that
  exceeds `content-length`. The connection window is still released. Before,
  the released capacity could cross the update threshold before the stream
  closed or was reset, so the peer got a useless stream `WINDOW_UPDATE`

* Send `GOAWAY` with `INTERNAL_ERROR` and close the connection when the control
  service is not ready, also while the publish service is ready
  (RFC 9113 §6.8). Before, with a ready publish service the failure was
  ignored, and requests were served until the next control event. When both
  services failed, the connection closed without `GOAWAY`, since the
  dispatcher's stop item waits for readiness and never reached the service

* Pass on the connection send capacity reserved for a stream waiting in
  `poll_send_capacity()` when its send side closes, and add
  `cancel_send_capacity()` to `StreamRef` and `client::SendStream` for callers
  that stop polling. Before, a stream woken for capacity kept the reservation
  until it polled again, sent data or closed both sides, so other streams
  waited until their capacity timeout, or indefinitely without one. A stream
  that closed its send side while queued could still be given capacity

* Send the initial connection `WINDOW_UPDATE` for any
  `set_initial_connection_window_size()` above 65,535. Before, an increase
  below the update threshold, a quarter of the window, was not sent, so with a
  window of up to 87,378 bytes the peer could send only 65,535 bytes until up
  to 16 KiB of received data was consumed

* Raise `set_initial_connection_window_size()` values below 65,535 to 65,535,
  the size the connection window starts with. Before, once the first 65,535
  bytes were received, the window was replenished only up to the smaller value,
  and with 0 the connection could receive no more data. Document that
  `set_initial_window_size(0)` stops the peer from sending body data

* Do not panic when a stream waiting for send capacity is dropped during
  thread-local destruction, as when a runtime kept in a thread local is
  dropped on thread exit. Before, unregistering its capacity timeout accessed
  the already destroyed timer storage, and the panic aborted the process

* `SimpleClient::is_ready()` returns `false` for a failed or disconnecting
  connection, like `reserve()` and `ready()`. Before, it checked only the
  active stream count and reported a closed connection as ready. Document that
  `disconnect_on_drop()` applies to both halves of a stream and disconnects
  only if a half is dropped unfinished

## [4.7.2] - 2026-12-07

* Speed up HPACK encoding when a field such as `x-request-id` has many different
  values in the dynamic table, without changing the encoded headers. Changes to
  `Date` alone do not allocate the extra index.

* Speed up HPACK decoding by passing indexed headers directly to the decoder callback

* Reuse HPACK dynamic-table entries for repeated response statuses such as `201`
  instead of inserting the same status again

## [4.7.1] - 2026-11-23

* Keep up to 256 released header maps per thread for reuse, matching the
  default max concurrent streams (was 64)

* Inline the HPACK header size computation when decoding header blocks

* Cache recently decoded `:path` literals per connection, so repeated
  non-indexed paths (nghttp2, h2load) skip Huffman decoding and UTF-8
  validation

* Add `StreamRef::send_response_shared()` and `StreamRef::send_trailers_shared()`,
  the encoded header block of a shared `Rc<HeaderMap>` is reused while the
  HPACK dynamic table is unchanged

## [4.7.0] - 2026-11-22

* `hpack::Decoder::decode()` takes `&mut Bytes` instead of
  `&mut Cursor<&mut Bytes>`, header blocks are parsed from a byte slice. Raw
  header strings that fit inline are copied and do not keep the frame buffer
  alive

* Decode Huffman-encoded header strings 1.4-1.9x faster: up to two symbols per
  table lookup and 8 input bytes per refill

* Add `ServiceConfig::max_headers()`

* Compute HPACK header sizes with fewer branches, the encoder computes a header
  size only when it may insert the header into the dynamic table

## [4.6.1] - 2026-11-19

* `StreamRef::send_trailers()` and `client::SendStream::send_trailers()` accept
  `&HeaderMap`, the trailers are encoded without taking the map. A map passed by
  value is no longer returned to the header map pool

* Decode Huffman-encoded header strings straight into the spare capacity of
  the buffer, without filling it with zeros first

## [4.6.0] - 2026-11-18

* Do not panic in debug builds when a pending send capacity wait moves to
  another task, such as a handler call spawned by the dispatcher after its
  first poll

* Reduce the size of the per-frame dispatcher future, `SETTINGS`, `GOAWAY`,
  error and stop handling are boxed off the `HEADERS`/`DATA` path

* Make the control service optional, the server and the client do not create
  a default control service, control events without a control service get
  the default `Control::ack()` response

* Add `server::handle_one2()` with an optional control service

## [4.5.1] - 2026-11-17

* Treat `RST_STREAM` for an idle stream as a connection error of type `PROTOCOL_ERROR`

* Send `RST_STREAM(STREAM_CLOSED)` for frames on a normally closed stream, only locally reset streams ignore late frames

* Count late `RST_STREAM` for a closed stream toward the stream resets limit

* Treat an invalid `PRIORITY` frame for an idle or closed stream as a connection error: `PROTOCOL_ERROR` for a self-dependency, `FRAME_SIZE_ERROR` for a length other than 5 octets

## [4.5.0] - 2026-11-12

* Recycle the header map of an encoded owned `Headers` frame, such as trailers

* Add `get_header_map()`, takes a header map from the per-thread pool

* Rename `recycle_header_map()` to `release_header_map()`, the old name is deprecated

* Allocate new header maps with capacity 8, and do not pool smaller maps

## [4.4.3] - 2026-11-12

* Look up HPACK encoder dynamic-table values newest first, so headers with a
  changing value (such as `date`) no longer scan every stale entry

* Decode HPACK Huffman strings with a bit-window lookup table instead of a
  4-bit state machine, and drop the 64 KB decode table

* Encode outgoing HEADERS from borrowed header names and values instead of
  cloning each header, and write single-frame header blocks with one copy

* Inline the common HPACK integer encode/decode paths, decode literals with an
  indexed name without cloning the table value, and skip the header-list size
  check when the peer did not set `SETTINGS_MAX_HEADER_LIST_SIZE`

## [4.4.2] - 2026-11-10

* Skip reset-waiter registration for publish handlers that complete immediately,
  preserving cancellation when a handler resets its stream during the first poll

* Release burst-sized capacity-timer buckets instead of caching them for the worker
  lifetime, and cache at most four drained buckets

* Deliver connection-failure disconnect notifications concurrently, so a stalled
  handler no longer delays or retains the other streams

* Release HPACK tables and the decoding buffer once a connection dispatcher stops,
  even while user code still holds a `StreamRef`

* Allocate closed-stream reset history on the first retained stream, never allocate it
  when reset history is disabled, and free it when the connection is released

* Free the stream map of a connection when its last stream closes after a burst of more
  than 512 concurrent streams, instead of keeping the peak allocation while idle

* Run keep-alive pings and the settings-acknowledgment timeout on the shared per-thread
  timer instead of two tasks per connection; closed connections release their timer
  state immediately. Deadlines now have one-second granularity and fire between the
  configured timeout and one second later

* Move the remaining `Bytes` payload into the final DATA frame instead of cloning it

* Wake senders blocked on the connection send window in FIFO order, only as many as
  the window allows, instead of waking every waiting stream on each connection
  WINDOW_UPDATE. Unused capacity of a woken sender is passed to the next one, and the
  capacity timeout of a queued sender is extended while the peer keeps opening the
  connection window

* Share one readiness pool per thread for `handle_one` connections instead of
  allocating a pool for each connection

* Release excess timer map and batch capacity every 30 seconds after a connection
  or stream burst, instead of keeping it while the timer driver runs

## [4.4.1] - 2026-11-04

* Manually implement forward_xxx macros

## [4.4.0] - 2026-10-21

* Skip redundant stream scans for connection-level WINDOW_UPDATE frames when
  connection send capacity was already available

* Avoid retaining connection state and I/O references while SETTINGS and keep-alive
  ping timers sleep

* Saturate the keep-alive ping statistic at `u16::MAX` instead of panicking in
  overflow-checked builds or wrapping to zero

* Remove cancelled client-pool waiters promptly and forward unused capacity
  notifications so cancellation cannot strand other waiting requests

* Skip client-pool connections with no available stream capacity, allowing requests
  to use another connection or wait for pool capacity instead

* Treat a zero reset-stream history limit as disabled retention, avoiding an infinite
  loop when a stream is closed or reset

* Disconnect open streams and wake their waiters when a server connection future is
  cancelled, breaking the connection-stream ownership cycle even with publish calls in flight

## [4.3.0] - 2026-10-17

* Replace `nanorand` with `fastrand`. `nanorand` does not link `advapi32` on Windows
  (unresolved `SystemFunction036`), and the client pool seeded a new generator from
  the OS for every request

* Avoid temporary byte slices when consuming HPACK headers and discard string prefixes
  before slicing values, allowing more short values to use inline storage

## [4.2.0] - 2026-10-05

* Client APIs take a `secure` flag instead of `ntex_http::uri::Scheme`,
  `Connector::scheme()` and `ClientBuilder::scheme()` are renamed to `secure()`

* Update to ntex-http 2.0

* `StreamRef::send_response()` accepts `&HeaderMap`, the header block is encoded without
  taking the map

* `Server::control()` accepts a service factory, the control service is created per
  connection, `ServerError::ControlService` reports its init error, `handle_one()` takes
  the control `Pipeline`. Control readiness is checked without allocating per frame,
  the control service is shut down with its connection

* Add `recycle_header_map()`, decoding of a header block reuses the allocation of a recycled
  `HeaderMap`

## [4.1.0] - 2026-10-02

* Send the control service GOAWAY and close the connection when the publish service
  fails readiness, the connection was left open

* Fail streams with `WriteTimeout` on write timeout, `ReadTimeout` was reported

* Reset active stream counters when a connection error or disconnect fails all streams,
  `active_streams()` kept counting the failed streams

* Do not answer a received RST_STREAM with RST_STREAM (RFC 9113 §5.4.2)

* GOAWAY frames report the last stream opened by the peer, `last_stream_id` was always 0

* Client treats HEADERS on a server-initiated stream as a connection error, push is not enabled

* Check `content-length` when a message ends with the headers or with trailers,
  a `304` response can describe the omitted body

* `Client` pool wakes waiting requests when a stream is released, including
  cancelled streams, waiters were woken only on the end of a response

* Server graceful shutdown sends GOAWAY(NO_ERROR) with the last processed stream (RFC 9113 §6.8)

* Accept `te: trailers` case-insensitively, drop unknown HEADERS flags instead of keeping them

* DATA frames with the `PADDED` flag are encoded with a pad length field, the frame was malformed

* The rapid-reset ratio is measured over recent streams, a long-lived connection allowed
  an unbounded burst of resets

* Exceeding the rapid-reset limit closes the connection with ENHANCE_YOUR_CALM instead of FLOW_CONTROL_ERROR

* Trailers with pseudo-headers are a stream error (RFC 9113 §8.1), the pseudo-headers were dropped

* Resetting a stream twice refreshes its pending reset entry, a duplicate entry forgot the stream early

* Keep-alive accepts only the PING ACK carrying the payload of the last keep-alive ping,
  any PING ACK was treated as a pong

* Client `RecvStream` is woken when the stream is reset locally, including capacity timeout and resets through `StreamRef`

* GOAWAY with a non-zero stream identifier is a connection error (RFC 9113 §6.8)

* Ignore invalid PRIORITY frames for idle and closed streams, an idle stream must not be reset

* Add `StreamRef::is_reset()`, `StreamRef::on_reset()` and the same methods on `SendStream`,
  `on_reset()` returns an io waiter that completes when the stream is reset or the connection closes

* Document that only one task at a time may send payload or wait for send capacity on a stream,
  debug builds panic on concurrent capacity waiters

* Add `StreamRef::send_informational()`, sends `1xx` interim responses before the final response

* Add `Control::Expect` for requests with `Expect: 100-continue`, created by the application layer,
  `ControlAck::into_expect()` returns the request back with the result

* `StreamEof::Data` carries the receive-window `Capacity` of the final DATA frame, the connection
  window was released before the application consumed the data, `StreamEof` is not `Clone`

* Remove `StreamRef::poll_send_reset()` and `SendStream::poll_send_reset()`

* `SimpleClient::on_disconnect()` returns `ntex_io::Waiter<'static>`, `OnDisconnect` is removed from ntex-io

* Stream reset cancels all in-flight publish calls of the stream (HEADERS, DATA, trailers),
  only the HEADERS publish call was cancelled on reset

* Add `ServiceConfig::set_max_inflight_messages()`, limits in-flight service calls
  of a connection, default is 16,384

* Capacity timer task cancellation, e.g. on runtime shutdown, releases registered stream references

* DATA frame exceeding the stream receive window does not trigger a stream WINDOW_UPDATE
  before the stream reset

* A received GOAWAY honors `last_stream_id` (RFC 9113 §6.8): only locally initiated streams
  above it are failed, remaining streams complete, new streams are refused with
  `ConnectionError::GoAway`, the connection closes once the remaining streams are done

* Sending payload waits for the io write back-pressure release, a peer with large flow-control
  windows that does not read could make the sender buffer unbounded data

* Stream window updates do not restart the capacity timeout while the connection
  window is exhausted

* Waiting for send capacity fails with `OperationError::Closed` once the send side
  is closed, instead of waiting forever or reporting capacity

* Sending empty payload without eof does not wait for send capacity and does not
  send an empty `DATA` frame

* Remove unused `PseudoHeaders::request()`, `set_status()`, `set_scheme()`, `set_protocol()`
  and `set_authority()`, pseudo header fields are public

* Remove unreachable `Stream` re-export, unused `client::Observer` and `unstable` feature,
  `ClientBuilder::with_default()` and `SimpleClient::connection()`

* Fix build with the `trace` feature, API docs updates

* Close the connection with `SETTINGS_TIMEOUT` if the peer does not acknowledge local settings
  in time, new `ServiceConfig::set_settings_timeout()` (default 5 seconds) and
  `ConnectionError::SettingsTimeout`

* Server resets a request with the `:protocol` pseudo header with `PROTOCOL_ERROR`, extended
  CONNECT is not enabled

* Client validates a response to a `HEAD` request as a response without content, its
  `content-length` header was checked against the response `DATA`

* Client delivers interim `1xx` responses and waits for the final response, a following `HEADERS`
  was rejected as trailers without end of stream, an interim response with `END_STREAM` or `101`
  status is malformed (new `StreamError::InvalidInformational`)

* Client ignores late `HEADERS` for its closed streams without updating the last peer stream id,
  `HEADERS` for an idle client stream is a connection error

* Late frames for closed streams are not connection errors, `WINDOW_UPDATE` is ignored, `DATA`
  is reset with `STREAM_CLOSED`, trailers for a reset stream are ignored, frames for idle
  streams are still connection errors

* A publish call of a remote stream is cancelled only if the stream is reset during the call,
  request data after a complete response and the final message of a reset stream are published

* Document that a remote stream reset outside of a publish call does not get the final message

* Stream `WINDOW_UPDATE` is not sent for streams with a closed receive side, consumed data
  still releases the connection window

* Client does not fail a complete response on `RST_STREAM(NO_ERROR)`, the reset only stops
  the request body and is not counted as a reset

* Released stream slots wake a waiting request per free slot, a dropped woken request passes
  the wake up to the next waiting request

* Requests waiting for a stream slot fail on disconnect, keep-alive and read timeouts and
  graceful disconnect instead of waiting forever

* Capacity timeout resets the stream with `CANCEL` and does not count toward the stream resets
  limit. Default capacity timeout is 5 seconds

* Connection receive window is released when received data is consumed, the window bounds
  unconsumed data of all streams. Default connection window size is 4 MiB

* Ignore RST_STREAM for unknown or forgotten streams instead of a connection error

* Stop the capacity timer when a stream closes or fails, the timer does not keep closed streams
  alive

* Dropping a pending `send_capacity()` future stops the capacity timer, the stream is not reset
  with `FLOW_CONTROL_ERROR` without a waiter

* Control service failure fails open streams and publishes `Disconnect` for them, pending
  handlers do not block the connection shutdown

* PRIORITY frame with an invalid length is a stream error `FRAME_SIZE_ERROR`

* Accept `CONNECT` requests without `:scheme` and `:path`, reject them if present. Client omits
  `:scheme` and `:path` for `CONNECT` requests

* HPACK encoder compacts dynamic table entries, entries do not pin application buffers

* HPACK decoder compacts dynamic table entries with `trimdown()`, entries do not pin read buffers

* Client treats `SETTINGS_ENABLE_PUSH=1` from the server as a connection error `PROTOCOL_ERROR`,
  add `ConnectionError::UnexpectedEnablePush`

* Requests, responses and trailers over the peer's `SETTINGS_MAX_HEADER_LIST_SIZE` fail with
  `OperationError::HeaderListTooLarge`. `send_trailers()` returns `Result`

* Cap the HPACK encoder table at 4096 bytes, the peer's larger `SETTINGS_HEADER_TABLE_SIZE`
  is not used

* Use RFC 9113 error codes for frame decoding errors (`FRAME_SIZE_ERROR`, `FLOW_CONTROL_ERROR`,
  `COMPRESSION_ERROR`), GOAWAY debug data contains the decoding error. Add `FrameError::reason()`
  and `FrameError::InvalidInitialWindowSize`, fix swapped SETTINGS payload length errors

* A response without `:status` or with request pseudo-headers is a stream error with
  `PROTOCOL_ERROR`. Remove unused `ConnectionError::MissingPseudo` and
  `ConnectionError::UnexpectedPseudo`

* Publish stream reset message for locally closed streams

* `SETTINGS_INITIAL_WINDOW_SIZE` that overflows a stream send window is a connection
  `FLOW_CONTROL_ERROR`, instead of a stream reset

* Send the SETTINGS ACK after the peer's settings are applied

* The first frame from the peer must be SETTINGS, otherwise the connection is closed
  with `PROTOCOL_ERROR`. Add `ConnectionError::MissingSettings`

* Streams over the concurrency limit are always refused with `REFUSED_STREAM` and count
  toward the rapid reset limit, instead of closing the connection on the second overflow.
  Remove `ConnectionError::ConcurrencyOverflow`

* During shutdown all new streams are refused, DATA for refused streams is ignored

* Client assumes a limit of 100 concurrent streams until the peer's SETTINGS arrive,
  instead of no limit

* Wake streams waiting for send capacity when `SETTINGS_INITIAL_WINDOW_SIZE` grows the
  stream windows, senders stalled until the capacity timeout

* Add `ClientBuilder::connect_timeout()` and `ClientBuilder::disconnect_timeout()`

* Remove unused `control::Terminated`

* Document all public items and fix inaccurate API docs

* Reset only the stream on requests with missing or unexpected pseudo headers, instead of
  closing the connection, add `StreamError::MissingPseudo` and `StreamError::UnexpectedPseudo`

* Remove unused `FrameContinuationError::Malformed`

* Reset only the stream, instead of closing the connection, on malformed, too large or
  self-dependent header blocks and self-dependent PRIORITY frames, add `Frame::Invalid`,
  `frame::InvalidFrame` and `StreamError::InvalidFrame`

* Ignore DATA frames received on streams that were reset locally, instead of replying
  with `STREAM_CLOSED` resets

* Enforce the header list size limit on decoded headers, `Headers::load_hpack()` accepts `max_list_size`

* Count every header field toward `max_headers`, not only distinct names

* Fix quadratic copying when joining CONTINUATION frames

* Replace the generic length delimited codec with a dedicated HTTP/2 frame decoder

* Do not copy GO_AWAY debug data on decode, `GoAway::load()` accepts `Bytes`

* Reject DATA frames that exceed the receive window, with a `FLOW_CONTROL_ERROR` stream
  reset or connection error, add `StreamError::RecvWindowExceeded` and
  `ConnectionError::RecvWindowExceeded`

* `Codec::set_send_frame_size()` panics unless the size is between 16,384 and 16,777,215,
  a zero size made the encoder loop forever

* Count DATA frame padding toward flow control, add `frame::Data::flow_controlled_len()`

* Update to ntex-codec 2.0

* Export `client::ClientDisconnect`, the future returned by `SimpleClient::disconnect()`

* Wake a pending `RecvStream::recv()` when `SendStream` resets the stream, is dropped
  unfinished, or fails to send

* Apply the capacity timeout to `send_capacity()` and `poll_send_capacity()`, not only to
  payload sending, a stale capacity timer of a closed stream is ignored

* Client `SendStream` is not cancelled when `RecvStream` is dropped, the request body
  can be sent after the response is received

* Graceful disconnect waits for outstanding stream reservations, a reserved stream
  can be opened during graceful disconnect

* Add `SimpleClient::reserve()` and `StreamReservation`, a stream counted as active until
  the reservation is dropped or its request's stream is closed

* Add `SimpleClient::on_capacity()`, a callback called when a client stream is released,
  the peer changes its concurrent stream limit, or the connection is closed

* Fix `SimpleClient::active_streams()` returning `0` until the peer sends `MAX_CONCURRENT_STREAMS`

* Rename `ClientBuilder::maxconn()` to `ClientBuilder::connection_limit()`, to match the ntex http client pool configuration

## [4.0.1] - 2026-09-18

* Update api docs

## [4.0.0] - 2026-09-14

* Upgrade to ntex-service 5

* Service is used for Connector type

* http2 service use Service as handler type

## [3.13.0] - 2026-07-25

* Add support for connection lifetime

* Fix connection flow control for canceled streams

## [3.12.1] - 2026-07-13

* Avoid pending reset time underflow #96

## [3.12.0] - 2026-06-08

* Add "capacity" availability timeout

* Add "max headers" check, default is 96 headers

## [3.11.1] - 2026-05-05

* Add SendStream::send_pages() method

## [3.11.0] - 2026-05-05

* Add StreamRef::send_pages() method

## [3.10.0] - 2026-05-05

* Use new codec api with BytePages support

## [3.9.1] - 2026-04-07

* Cleanups

## [3.9.0] - 2026-04-02

* Update to ntex-error 2.0

## [3.8.1] - 2026-03-08

* Update ntex-error

## [3.8.1] - 2026-03-08

* Service name for simple client

## [3.8.0] - 2026-03-07

* Use ntex-error::Error

## [3.7.1] - 2026-02-16

* ServiceConfig is not Clone

## [3.7.0] - 2026-02-16

* SharedCfg is not Copy

## [3.6.2] - 2026-02-11

* Better clippy configuration

## [3.6.1] - 2026-02-02

* Make control module public

## [3.6.0] - 2026-02-02

* Refactor control messages

## [3.5.0] - 2026-01-29

* Use ntex_dispatcher::Dispatcher instead of ntex-io

## [3.4.0] - 2026-01-17

* Update bytes and codec apis

## [3.3.0] - 2026-01-04

* Use Bytes::advance_to() instead of .split_to()

## [3.2.0] - 2025-12-17

* Upgrade to ntex-service v4

## [3.1.0] - 2025-12-04

* Refactor stream ID validation and error handling #71

* Naming for ServiceConfig and ClientBuilder

## [3.0.0-pre.1] - 2025-11-30

* Set default max concurrent streams

* Fix spec compliance issues

## [3.0.0-pre.0] - 2025-11-27

* Update MSRV 1.85

* Use shared configuration

## [1.14.2] - 2025-11-12

* Update MSRV 1.82

## [1.14.1] - 2025-11-12

* Resolve keep-alive handling for idle state

## [1.14.0] - 2025-11-06

* Fix idle pings handling

## [1.13.0] - 2025-09-10

* Use ahash instead of fxhash

## [1.12.0] - 2025-07-08

* Use new errors from ntex-http

## [1.11.0] - 2025-07-01

* Allow to skip frames for unknown streams

## [1.10.0] - 2025-06-29

* Generate unique id for simple client

## [1.9.0] - 2025-06-13

* Update nanorand 0.8

## [1.8.6] - 2025-03-12

* Simplify delay reset queue

## [1.8.5] - 2025-02-12

* Fix handle for REFUSED_STREAM reset

## [1.8.4] - 2025-02-10

* Refactor delay reset queue

## [1.8.3] - 2025-02-09

* Re-calculate delay reset queue

## [1.8.2] - 2025-02-08

* Better handling for delay reset queue
* Fix connection level window size handling

## [1.8.1] - 2025-01-31

* Fix connection level error check

## [1.8.0] - 2025-01-31

* Add Client::client() method, returns available client from the pool

## [1.7.0] - 2025-01-30

* Add disconnect on drop request for client

## [1.6.1] - 2025-01-14

* Expose client internal connection object

## [1.6.0] - 2025-01-13

* Expose client internal information

## [1.5.0] - 2024-12-04

* Use updated Service trait

## [1.4.1/2] - 2024-11-07

* Fix type recursion limit

## [1.4.0] - 2024-11-04

* Use updated Service trait

* Better rediness error handling

## [1.3.0] - 2024-10-26

* Do not close connection if headers received for closed stream

## [1.2.0] - 2024-10-16

* Better error handling

## [1.1.0] - 2024-08-12

* Server graceful shutdown support

## [1.0.0] - 2024-05-28

* Use async fn for Service::ready() and Service::shutdown()

## [0.5.5] - 2024-05-01

* Fix ping timeouts handling

## [0.5.4] - 2024-04-23

* Fix Config::frame_read_rate() method

## [0.5.3] - 2024-04-23

* Add frame read rate support

* Limit "max headers size" to 48kb

* Limit number of continuation frames

* Do not decode partial headers frame

* Optimize headers encoding

## [0.5.2] - 2024-03-24

* Use ntex-net

## [0.5.1] - 2024-03-12

* Rename `ControlMessage` to `Control`

## [0.5.0] - 2024-01-09

* Release

## [0.5.0-b.0] - 2024-01-07

* Use "async fn" in trait for Service definition

## [0.4.4] - 2023-11-11

* Update ntex-io

## [0.4.3] - 2023-10-16

* Drop connection if client overflows concurrent streams number multiple times

* Drop connection number of resets more than 50% of total requests

## [0.4.2] - 2023-10-09

* Add client streams helper methods

## [0.4.1] - 2023-10-09

* Refactor Message type, remove MessageKind::Empty

* Refactor client pool limits

## [0.4.0] - 2023-10-03

* Refactor client api

* Add client connection pool

## [0.3.3] - 2023-08-10

* Update ntex deps

## [0.3.2] - 2023-06-23

* Fix client connector lifetime constraint

## [0.3.1] - 2023-06-23

* Refactor dispatcher, do not wrap services to a Pipelines

## [0.3.0] - 2023-06-22

* Release v0.3.0

## [0.3.0-beta.2] - 2023-06-21

* Fix handling stream capacity

* use ContainerCall instead of ServiceCall

## [0.3.0-beta.1] - 2023-06-19

* Use ServiceCtx instead of Ctx

## [0.3.0-beta.0] - 2023-06-16

* Migrate to ntex-service 1.2

## [0.2.5] - 2023-06-15

* Fix receive header handling for local streams

## [0.2.4] - 2023-05-11

* Expose connection stats

## [0.2.3] - 2023-04-12

* Better connection error info

## [0.2.2] - 2023-04-11

* Handle RST_STREAM, WINDOW_UPDATE, DATA for closed streams

## [0.2.1] - 2023-01-23

* Do not wait for capacity if it is availabe

## [0.2.0] - 2023-01-04

* Release

## [0.2.0-beta.0] - 2022-12-28

* Migrate to ntex-service 1.0

## [0.1.6] - 2022-12-02

* Fix KeepAlive handling

## [0.1.5] - 2022-11-10

* Drop server handler future if stream get reset

## [0.1.4] - 2022-07-13

* Disconnect client connection on client drop

## [0.1.3] - 2022-07-12

* Call publish service on connection error

## [0.1.2] - 2022-07-11

* Fix header_table_size setting handling #128

## [0.1.1] - 2022-07-07

* Allow to set client scheme and authority

## [0.1.0] - 2022-06-27

* Initial release

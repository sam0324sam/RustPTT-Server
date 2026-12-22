# RustPTT floor control (RustpttFloor)

The server is the single judge of who may talk in a channel, so two near-simultaneous presses
can never both win, and the talker hears the permit beep only once the floor is really theirs.
Server and client are always the same release; there is no fallback for older versions.

## Message

TCP message type **103 = RustpttFloor** (defined in `src/Mumble.proto`, byte-identical in the
RustPTT client):

```
message RustpttFloor {
	enum Kind {
		KIND_UNSPECIFIED = 0;
		REQUEST = 1;   // client -> server: PTT pressed, I want the floor
		GRANTED = 2;   // server -> requester: you hold the floor
		DENIED = 3;    // server -> requester: someone else holds it (session = holder)
		RELEASE = 4;   // client -> server: PTT released (sent after the voice terminator)
		TAKEN = 5;     // server -> the other members of the channel: session now holds the floor
		IDLE = 6;      // server -> channel members (incl. the old holder): the floor is free
		REVOKED = 7;   // server -> holder: the floor was taken away (reason: "tot", "silence", "moved")
	}
	optional Kind kind = 1;
	optional uint32 request_id = 2;  // chosen by the client in REQUEST, echoed in GRANTED / DENIED, repeated in RELEASE
	optional uint32 session = 3;     // holder session (see Kind comments)
	optional uint32 channel_id = 4;
	optional string reason = 5;      // DENIED / REVOKED
	optional uint32 seq = 6;         // per-channel floor sequence number (below)
}
```

## The same message over UDP (type 5)

A lost TCP segment on a lossy, high-RTT link costs a retransmit timeout (often 1.5 s or more)
and blocks every floor message behind it. So every floor message also travels over UDP:

- **Format:** a UDP datagram whose plaintext is the header byte `5 << 5` (`0xA0`: UDP type 5,
  low 5 bits 0) followed by the RustpttFloor protobuf bytes, exactly the body of the TCP
  message. It is encrypted with the client's UDP crypto (OCB-AES128) like voice and ping. A
  datagram that fails crypto is dropped like any other bad UDP.
- **Client to server:** REQUEST and RELEASE go on TCP **and** UDP, whenever the client has a UDP
  socket and crypt (whatever its voice path; a blocked UDP just loses the copy). While a REQUEST
  waits for its answer, the client resends the UDP copy every 300 ms (same request_id) until
  GRANTED / DENIED, key up, or its 2 s answer timeout. The UDP copy of a RELEASE goes out twice,
  at once and 100 ms later.
- **Server to client:** every floor message goes on TCP, and also on UDP to each recipient whose
  UDP is proven (a valid datagram from it within the last 5 s, the same rule as voice). TAKEN and
  IDLE, which every listener needs at once, get one more UDP copy 20 ms later. The join snapshot
  goes on TCP only. Floor messages never go through the TCP voice tunnel.

Every message can therefore arrive twice and out of order. Both sides are idempotent:

### Server

- **Duplicate REQUEST** (a request_id already answered for that session): the same answer again,
  only on the path the duplicate came by (a UDP copy is answered over UDP, a TCP copy over TCP).
  It is never re-arbitrated. A repeated GRANTED goes out only while that grant still stands;
  after it was released or revoked the duplicate gets nothing. A repeated DENIED goes out as it was.
- **RELEASE** frees the floor only if the sender holds it under the same request_id. A late
  RELEASE of an older press never frees a newer grant; a repeated RELEASE is a no-op.
- A new request_id is a new press (also by the holder, whose RELEASE may have been lost).

### seq

Each channel has a floor sequence number that only grows while the server runs. GRANTED and its
TAKEN carry the value of that grant; IDLE and REVOKED each take the next value; DENIED and the
join snapshot carry the current value (they change nothing).

### Client

- GRANTED / DENIED: the first copy for a request_id wins; later copies are ignored. A duplicate
  never causes a RELEASE, a second permit beep or a busy tone. Only a *first-seen* GRANTED that
  no press wants (its press ended at the answer timeout) is RELEASEd at once.
- TAKEN / IDLE / REVOKED are applied only if their seq is above the last seq applied for that
  channel. A first GRANTED's seq counts as applied, so a late IDLE of the previous hold cannot end
  the new one. The seq memory is cleared on every new connection (the server may have restarted).

## Server rules (per channel; voice target 0 only, other targets unchanged)

- State: holder session, its request_id, granted_at, last_voice_at.
- REQUEST: floor free, or held by the requester (a new press) -> GRANTED to the requester, TAKEN
  to the other members. Held by someone else -> DENIED (session = holder, reason "busy").
- Voice from a session that does not hold the floor is not relayed; the sender gets DENIED once
  per spurt ("busy", or "no_floor" when nobody holds it). The releasing holder's own packets
  still in flight are relayed for 500 ms but never take the floor again.
- Release, followed by IDLE to every member: RELEASE from the holder (matching request_id); the
  holder's voice terminator (after relaying it); the holder disconnects or moves away (REVOKED
  "moved" if still connected); no voice for 5 s after GRANTED or 3 s after the last voice packet
  (REVOKED "silence"); a hard limit of 65 s held (REVOKED "tot"; the client TOT is 60 s).
- Right after ServerSync, and after every channel change, the server sends the client one
  snapshot for its channel: IDLE, or TAKEN with the current holder.
- Terminator resend: a terminator relayed over UDP is sent twice more, 20 ms and 40 ms later
  (never over the TCP tunnel).

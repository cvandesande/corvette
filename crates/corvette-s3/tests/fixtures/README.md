# TLS test fixtures

Throwaway self-signed ECDSA P-256 certificates and their private keys, generated 2026-11-25 with:

`openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -days 36500 -nodes -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost,DNS:pieces.localhost"` (the `wronghost-*` pair uses `-subj "/CN=wronghost.example" -addext "subjectAltName=DNS:wronghost.example"`), converted to DER with `openssl x509 -outform der` and `openssl pkey -outform der`.

They are test material only, valid until 2126, never used against any real endpoint; the private keys carry no value and exist so offline TLS tests can complete a handshake on loopback.

# Security rules

Agreed with the navigator 2026-12-01 (cb-zeih.1). A change to this file waits for the navigator's
approval in the fleet view's Team decisions before it ships.

- **Validate and sanitize all untrusted input.** Never trust data coming from users, APIs, files,
  or external services. Enforce strict allowlists for expected types, lengths, formats, and ranges
  on the server side—client-side validation is for UX, not security.
- **Use parameterized queries and safe APIs.** Prevent injection attacks (SQL, command, LDAP, XSS)
  by using prepared statements/parameterized queries for databases, avoiding shell execution with
  concatenated strings, and contextually encoding output rendered in the UI.
- **Apply the Principle of Least Privilege (PoLP).** Every user, service account, container, and
  database connection should have only the minimum permissions required to perform its specific
  function—nothing more.
- **Never hardcode secrets or credentials.** Keep API keys, database passwords, signing keys, and
  tokens out of source code and version control. Use dedicated secret managers, environment
  variables at runtime, and automated secret-scanning hooks in CI/CD.
- **Enforce strong authentication and access control on every request.** Verify who the user is
  (authentication, ideally with MFA and proven protocols like OAuth 2.1/OIDC) and what they are
  allowed to do (authorization) on every backend endpoint—never rely on hidden UI elements or
  client-supplied role flags.
- **Use modern, standard cryptography—never roll your own.** Rely on vetted, up-to-date libraries
  for TLS in transit, AES-256-GCM or ChaCha20-Poly1305 at rest, and Argon2id or bcrypt for password
  hashing. Avoid deprecated algorithms like MD5, SHA-1, or ECB mode.

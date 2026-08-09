# Security

## Scope

The project controls a user-owned browser session through a local extension and Native Messaging host. Security issues involving task identity, duplicate submission, origin/worker confusion, Native Messaging framing, unexpected browser access, or credential exposure are in scope.

## Reporting

Use GitHub's private security-advisory mechanism for the repository when available. Do not include real credentials, cookies, private browser data, or unrelated personal information in a report.

## Design constraints

The public protocol should not provide a generic remote-code-execution primitive. Browser tasks must not be able to supply arbitrary JavaScript, arbitrary CDP calls, arbitrary native commands, or arbitrary filesystem paths.

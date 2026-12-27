# Security

## Reporting

Please do not write it into an issue. Use
[Report a vulnerability](https://github.com/xwings/kerness/security/advisories/new)
on GitHub, which only the maintainers can read. If that page is not there for you, open
an issue that says that you have something to report, and nothing about what it is.

Say which version it is, and what a harness file, a model or a page has to contain for
it to happen. A file that `kerness run` can be started with is the best report there
is.

Fixes go into the newest release.

## What counts

Kerness promises that agents can do what the access policy allows and nothing else, and
that a harness file gets nothing that nobody granted. So these are vulnerabilities:

- A file is read or written, or a command or a server started, although the policy does
  not allow it, whatever a model, a tool, a server or a harness file says.
- Somebody agrees to something else than what they are shown, for example because of
  characters that a terminal does not print.
- A key ends up in a log, in an error, in a session file, or with a service it is not
  meant for.
- A file, a reply or a server that is made for it brings the program down, or has it
  take up memory without end.

## What does not

[Access and trust](https://github.com/xwings/kerness/blob/main/docs/access.md#what-this-does-not-protect-you-from)
says what Kerness does not protect you from. Above all, it is no sandbox: a command that
was allowed runs with your rights, and a model can be talked into using what it was
given. A way to make that harder is welcome as an ordinary issue.

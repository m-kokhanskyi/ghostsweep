# Security

ghostsweep stops processes, deletes build directories and can run a project's teardown command, so please take these seriously:

- a way to make it stop or delete something it should keep;
- a way to run a teardown command that the user did not trust;
- a secret that reaches the log, the report or a notification.

Please do not open a public issue. Use **Security → Report a vulnerability** on the [repository page](https://github.com/m-kokhanskyi/ghostsweep/security), which opens a private report.

Only the latest version gets fixes.

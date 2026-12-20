# Reporting a security issue

Please keep suspected vulnerabilities out of public issues and pull requests.
Use the **Report a vulnerability** button on [GitHub Security](https://github.com/PocketTSQL/pockettsql/security) if available.
If the button is missing, email the maintainer privately using the address
in the `From` header of [this maintainer commit](https://github.com/PocketTSQL/pockettsql/commit/513586d4bd9fd0f22596c5df6ace49be686e8698.patch).
Use `[PocketTSQL security]` in the subject line.

Include the affected commit or release, operating system, relevant server options,
expected behavior, observed impact and a minimal reproduction using synthetic data.
Mention whether the client needs credentials or network access. Redact passwords,
connection strings, tokens and identifying details. Please do not attach production
databases, backups, private keys or raw network captures.

## Running the examples

The Quick Start uses a demo password and an unencrypted loopback connection.
Keep the database and health endpoints local. Do not expose the example to a
shared network. Review the [server guide](https://pockettsql.com/docs/server/)
before changing the bind address or configuring TLS.

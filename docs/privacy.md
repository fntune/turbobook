# Turbobook privacy

## Local notebooks

Turbobook runs local Python notebooks on your computer. Notebook files can contain code, output, and metadata. Local session and recovery files can also contain notebook content. Saving a notebook to a synced directory makes it available to the sync service you chose.

## Agents and external services

When you connect an agent, it can read notebook content within its configured scope. The agent may send prompts, selected code, variable previews, or results to its provider. Check that provider's settings and privacy terms before connecting it. Code you run can read files and contact external services with the permissions available to the process.

A database connection sends queries to the database you select. A remote session processes data on the host you choose. Check the destination before running code or sending data. Do not put access tokens in cells or outputs.

## Usage and support

The v0.2.0 release does not send product analytics. These statements apply to Turbobook itself. External tools, code you run, and operating system diagnostics have their own controls.

You control the files you save. To remove a notebook, close its sessions and delete the file and any exported copies. Check backups, recovery data, and synced copies separately. Contact the relevant provider for data it holds.

For questions, use [Turbobook support](support.md). Keep personal information out of public issues. Follow the [private reporting instructions](../SECURITY.md) for security concerns.

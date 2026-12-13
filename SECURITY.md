# Security

## Reporting a security problem

Please report it privately, not in a public issue, so a fix can ship before the problem is public: use the **Report a vulnerability** button on this repository's [Security tab](../../security/advisories/new).

Include the version (`osearch --version`), your system, and the steps to reproduce.

A problem in one of the programs osearch runs (donsetch, moli, Obscura, crawl4ai, yt-dlp) belongs to that project.

## Supported versions

Only the latest release gets security fixes. osearch doesn't update itself: download the new release to update it, and run `osearch update` for the programs it reads pages with.

## How osearch handles your data

- **API keys** are read from environment variables or the file you point osearch at. They are removed from the request details saved with each run.
- **Saved logins** (`osearch login <site>`) are encrypted for your Windows user on Windows. On Linux and macOS they are in a file only your user can read, not encrypted.
- **Runs** keep every page and raw answer on your disk. A page read through a saved login can contain your own account details, so look through a run before sharing it.
- **The web UI** (`osearch ui`) listens on this computer only and has no sign-in. It refuses requests from other websites' pages.
- **What leaves your computer:** your questions go to the search engines, and page addresses to the sites and readers that fetch them. Pages go to a synthesis model only when you set one up. osearch has no usage tracking.
- **Downloads** made by `osearch update` are checked against the SHA256 their project publishes.

## Web pages are untrusted

osearch hands text from the open web to AI agents, and a page can contain instructions aimed at them. Summaries end with a reminder that page text is data, not instructions. Treat what an agent does after reading the web with that in mind, especially if it can run commands or reach your accounts.

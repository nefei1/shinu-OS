# Developer Instructions

## GitHub Access

- If the GitHub CLI (`gh`) is unavailable, not installed, or cannot be used in the current environment, continue working through the GitHub REST API instead of stopping or treating the missing CLI as a blocker.
- Use the available authenticated GitHub API integration or an authorized API client to perform the required repository operations, including reading files, inspecting branches and pull requests, creating or updating files, creating commits, and checking CI results.
- Preserve the current repository, branch, and pull-request workflow. Before writing, verify the target repository and branch; when updating an existing file, use its current blob SHA to avoid overwriting concurrent changes.
- Never expose, print, commit, or otherwise disclose GitHub tokens or other credentials. Use only credentials already made available through the approved environment or integration.
- If the GitHub API is also unavailable or the required permissions are missing, report the exact limitation and what could not be completed. Do not claim that an operation succeeded unless the API confirms it.

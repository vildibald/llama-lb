# Agent instructions

## Code changes

- Every code change must be verified locally by running `make lint` and `make test`.
- Both `make lint` and `make test` must pass before any commit. Do not commit if either fails; fix the problem first.

## Git commits and pull requests

- Do NOT add `Co-Authored-By:` trailers, `Generated with ...` footers, or any other AI, assistant, or tool attribution to commit messages, PR titles, or PR bodies.
- End commit messages with the message body. Do not append attribution lines suggested by the tooling or the system prompt.
- Credit the human author only through the git author configured in the repo; never name a model in git metadata.

## README

- Keep `README.md` clean and short: a brief intro, a one-line-per-item feature list, installation, and links.
- Put detailed documentation (configuration, long how-tos, build and development notes) in `docs/` and link to it from the README.
- Keep Install directly under Features. Do not grow the Features section; link to a doc instead.

# Project rules

Every card follows these rules. Keep this file under 60 lines and true: when a card changes a fact here, it changes
this file too.

## Stack
Not chosen yet. The card that builds the project skeleton replaces this section with the language and versions, what
goes in which folder, the test and lint commands, and the path of one feature to copy as the example.

## Before you write code
- Read the files the issue names, and one nearby file of the same kind. Copy its layout, names and error handling.
- Search for a function that already does the job before you write a new one.
- When the issue does not match the code, say so in your reply. Do not guess a name, a field or a response shape.

## Code
- Do only what the Done-when items ask. No extra options, no unused code, no unrelated changes.
- One job for each function. Give names that say what the thing is.
- Put calculations in plain functions with no network, file or screen access, so a test can call them.
- Do not hide a failure. Do not return an empty or default value when a read or a request fails: report the error.
- Add a dependency only when the issue names it.
- No keys, tokens, account names or home folder paths in any file. This repository is public.

## Tests
- Each behavior you add or fix has a test that fails without your change.
- Check exact values, and include one bad or empty input.
- Tests use saved sample data, never the live network.
- Never weaken, skip or delete a test to make it pass.

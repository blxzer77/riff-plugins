# Sync Notes Scratchpad

We have a local Markdown notes app stored in a folder on each laptop.
Users edit notes on planes (offline) and also on two laptops at once.
When they reconnect, we want edits from both laptops to combine cleanly without
silently overwriting someone's paragraph. Also if the laptop dies halfway through
saving a note or writing our local sync index file, we must not end up with a
half-written file or re-upload the same change twice.

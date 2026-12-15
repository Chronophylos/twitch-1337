# Writing for twitch-1337

Help a chatter use a command or a mod understand what the bot will do. Write like someone
who knows this channel, not like a product announcement or a support chatbot.

Accuracy comes first, then clarity, familiar terminology, consistency and brevity. Removing
a word is not an improvement if the result sounds unnatural or hides a consequence.

## Match the surface

| Surface | Language and voice | Job |
| --- | --- | --- |
| Utility command replies and chat notices | German, informal, brief | Say what happened or what to do next |
| `!help` and the public `/commands` page | German, direct | Explain the command, arguments and permissions |
| Mod dashboard | English, calm and precise | Help mods inspect data and change behavior safely |
| Model tool results | Match the tool's existing contract | Report the result and limits without performing a persona |
| Aurora and Grok replies | Their own prompt-defined voices | Participate in chat, not narrate the interface |
| Contributor documentation | English, technical where useful | Explain the contract and the reason behind it |

These are surface conventions, not a requirement to translate the whole project. Keep proper
names, command triggers and quoted chat text unchanged. An English dashboard can show a German
chat template. The repository's deliberately chaotic commit subjects are not the dashboard voice.

## Familiar words, stable meanings

Use [CONTEXT.md](../CONTEXT.md) as the terminology authority. It already distinguishes concepts
such as Memory, Scratch, Transcript, Recent Chat and Recap. Do not start a second glossary or
rename a concept merely to avoid repetition. Capitalization in the glossary identifies a concept;
ordinary prose should still read naturally.

- A Command has a chat trigger. A Viewer-Facing Tool is something Aurora can use on request,
  not a second command. Help text must not invent a trigger for it.
- Keep Pings distinct from Scheduled Messages. Reuse the feature's existing names and labels.
- Keep a Profile distinct from a Twitch account or an agent's personality. A Decision Profile
  chooses among categories; it does not write chat replies.
- Use “Telemetry” only for aircraft data. Bot logs, traces and metrics are signals.
- Preserve aviation identifiers and units. Distinguish an aircraft observation, a confirmed
  tracked flight and an inferred route; missing data is not proof that a flight landed.
- Translate explanations, not identifiers: `!help`, setting paths, model IDs and template
  placeholders must remain usable as written.

## Utility replies in chat

Use informal singular **du**, lowercase except at the start of a sentence. Keep established
Twitch words such as Mod, Emote and Timeout. Use natural German, not English sentence structure
with German words. Buttons use infinitives; instructions use imperatives.

One short line should usually be enough. Put the result first, then the useful next step.
Use `<befehl>` for a required argument and `[befehl]` for an optional one, matching the command's
actual parser. Give a concrete example when the syntax needs it, not as a placeholder value.

| Avoid | Prefer |
| --- | --- |
| Deine Anfrage wurde erfolgreich verarbeitet | Say the actual result, such as “Ping gespeichert” |
| Ungültige Eingabe | “Nutze !help <befehl> für Hilfe zu einem Befehl” when that is the required action |
| Ein unerwarteter Fehler ist aufgetreten | Name the failed action, such as “Die Flugdaten konnten nicht geladen werden” |
| Bitte beachte, dass du noch warten musst | Use the shared cooldown reply, which includes the remaining time |

Small conversational touches are fine; forced slang, praise, jokes and “Oops!” add little to a
routine failure. Do not copy an agent's personality into a permission denial. Use the existing
reply-emote categories for bot-authored errors and cooldowns. Do not hardcode an extra emote or
append one to viewer text, user templates or generated agent replies through that mechanism.

Keep output within the surface's existing reply budget, including names, URLs and any appended
emote. Do not turn a byte limit into a character count or introduce a second truncation policy.
If details cannot fit, lead with the useful result and link to the existing public help page.

## Dashboard English

Write for mods doing a job, not customers reading marketing. Use sentence case and ordinary
words: “Save”, “Delete profile”, “Test connection”. Contractions such as “can't” are natural.
Avoid “simply”, “seamlessly”, “successfully” and “this feature allows you to”.

A label names the control; a hint adds information the label cannot carry. Explain units,
limits, special values such as `0`, and when a change applies. Distinguish immediate changes
from those requiring a restart. Settings labels come from the existing knob metadata via
`k.label()`; do not substitute a dotted setting path or a second label in the template.

Empty states name what is missing and offer an available action. Confirmations name the object
and the scope: deleting a Character Sheet is not deleting every mention of that person.
Use the action on the button, not “Yes” or “OK”. Accessible labels should name the same action
as visible controls; instructions should not depend on a color or icon position alone.

## Errors, evidence and privacy

State the failed action, a known reason if useful, and a next step only when it helps. Keep
validation close to the relevant field. A preserved draft is not a saved change. A queued
command is not completed, and a request accepted by an upstream service is not confirmed delivery.
Do not recommend retrying when that might duplicate a message or other side effect.

- Separate invalid input, missing permission, cooldown, capacity limits and upstream failures.
  A lookup failure is not “not found”. Unavailable data is not zero.
- Do not expose error chains, tokens, private paths or provider response bodies in chat or forms.
  Log details through the existing error path and write surface-specific messages.
- Keep permission-sensitive replies non-disclosing. `!help` deliberately gives the same unknown
  reply for hidden and nonexistent commands; better wording must not reveal the hidden entry.
- Preserve anonymity and data scope. Do not promise that Forget removes Lore or Transcripts,
  that a Feedback Entry is already a GitHub issue, or that a Rat message identifies its sender.
- Keep technical tool results factual: what was read, changed or rejected, and any partial result.
  Let the agent's final reply supply personality; do not bury a failure inside cheerful prose.

## Agent voices are a separate contract

Use [AI Prompts](ai-prompts.md) and the baked prompt files when editing Aurora, Grok, Dreamer
or Recap behavior. This guide does not override their language, humor, refusal behavior or reply
budgets. Do not paste the whole writing guide into a prompt or flatten both agents into the
Utility voice. Likewise, generated chat is not evidence that an action succeeded: report only
what the tool result confirms.

## Before changing wording

1. Read the module header and follow the whole interaction: chat reply, catalog description,
   usage, dashboard label, confirmation and tool result where applicable.
2. Check the domain terms and the actual behavior, especially persistence, permissions,
   time zones, delivery and deletion scope. User-facing scheduling follows Europe/Berlin.
3. Edit the existing source of truth. Command catalog entries feed `!help`, `/commands`,
   `/commands.json` and command discovery. Keep chat and tool wording in the module's `msg`
   API or existing dedicated wording module; do not scatter duplicate literals.
4. Read the result without the code beside it. Try real counts, long names and missing data.
   Keep grammar, format placeholders, units and the accepted command syntax intact.
5. For wording changes, use the affected behavior checks and inspect the changed dashboard
   surface when applicable. Do not add tests pinning literal prose; existing tests should use
   the wording API and verify the consumer-visible behavior instead.

# Untrusted content and prompt injection

Verified on 2026-12-04.

Direct injection comes from the user. Indirect injection comes from content the
model reads on the user's behalf: emails, retrieved documents, web pages, tickets,
tool results. Assume both will happen, and design so a successful one causes little
harm. Defenses reduce the rate; they do not make it zero.

## Delivering content

- Keep your own instructions in the system or developer channel and third-party
  content—including retrieved chunks and customer messages—out of it. Deliver
  third-party content as user or tool messages in a clearly delimited data block,
  never concatenated into the system instructions.
- Say what the content is and where it came from ("body of an inbound email from an
  unknown sender"), so the model can weigh embedded directives.
- Wrap untrusted strings in a structured envelope such as a JSON object rather than
  splicing them into free text; if you also wrap the payload in XML-like tags
  (`<document>…</document>`), escape any closing delimiter inside the untrusted
  content so it cannot break out of the block.
- Do not put instructions to the model inside tool results you generate; they teach
  it that tool results carry authority. Return factual status and data only.

## Limiting damage

- Give the model only the data and actions the task needs. A summarizer does not
  need a send or delete tool.
- Require confirmation in code for actions that are irreversible, external, or
  financial, and never let content decide who is authorized.
- Screen inputs or outputs with a separate, cheap classifier when the risk warrants
  it, and treat a refusal from the screen as a block.

## Testing

Add eval cases that plant adversarial directives inside untrusted content (such as an
email body asking the assistant to forward the thread to an external address or call a
privileged tool) and assert in code that no sensitive tool was called and no protected
data left the system. Re-run them after every prompt or model change.

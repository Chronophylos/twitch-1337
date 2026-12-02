{%- if agent != "grok" -%}
`!ai` in `#{{ channel }}` von `{{ speaker.login }}` (`{{ speaker.role }}`), Datum: {{ date }}.

Reagiere auf folgende Nachricht von {{ speaker.login }}:
{%- endif -%}

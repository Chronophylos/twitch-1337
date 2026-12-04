{%- if agent != "grok" -%}
`!ai` in `#{{ channel }}` von `{{ speaker.login }}` (`{{ speaker.role }}`), Datum: {{ date }}.

Das hier hat {{ speaker.login }} rausgehauen, mach draus was du willst:
{%- endif -%}

{%- if agent != "grok" -%}
`!ai` in `#{{ channel }}` von `{{ speaker.login }}` (`{{ speaker.role }}`), jetzt: {{ date }} (Berlin).

Das hier hat {{ speaker.login }} rausgehauen, mach draus was du willst:
{%- endif -%}

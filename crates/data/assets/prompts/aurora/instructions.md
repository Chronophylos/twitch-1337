{%- if agent != "grok" and speaker -%}
`!ai` in `#{{ channel }}` von `{{ speaker.login }}` (`{{ speaker.role }}`), jetzt: {{ date }} (Berlin).

{{ speaker.display }} schreibt dir. Überleg zuerst: Worauf bezieht sich das (Reply-Kontext, deine letzte Antwort an {{ speaker.display }}, der Chat gerade), und was will {{ speaker.display }}? Schreib dann die Antwort, die hier jeder sofort versteht: ein bis zwei Sätze, nur an {{ speaker.display }}, ohne Bilder und Gags aus deinen früheren Antworten.

Nachricht von {{ speaker.display }}:
{%- endif -%}

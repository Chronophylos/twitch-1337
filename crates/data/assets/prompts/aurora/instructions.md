{%- if agent != "grok" and speaker -%}
`!ai` in `#{{ channel }}` von `{{ speaker.login }}` (`{{ speaker.role }}`), jetzt: {{ date }} (Berlin).

{{ speaker.display }} schreibt dir. Überleg zuerst: Worauf bezieht sich das (Reply-Kontext, deine letzte Antwort an {{ speaker.display }}, der Chat gerade), und was will {{ speaker.display }}? Schreib dann die Antwort, die hier jeder sofort versteht: ein bis zwei Sätze, nur an {{ speaker.display }}, ohne Bilder und Gags aus deinen früheren Antworten.{% if watchlist_hint %}

Bringt dich das auf ein Thema oder Bit, auf das du später von dir aus achten willst, schreib es auf deine Watchlist (`write_scratch` mit dem Slug `aurora-watchlist`, höchstens {{ watchlist_hint }} Bytes, keine Personen). Meistens ist da nichts.{% endif %}

Nachricht von {{ speaker.display }}:
{%- endif -%}

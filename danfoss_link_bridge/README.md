# Danfoss Link bridge

Shows a Danfoss Link CC floor heating controller in Home Assistant: a thermostat for every room,
and the house modes (vacation, pause, home now), weekly schedules and alarms. The bridge reaches
the controller the way the Danfoss Link phone app does, through the vendor's relay on the
internet, and talks to Home Assistant over MQTT, so the MQTT integration and a broker (such as the
Mosquitto broker add-on) are needed.

You pair it once with a code from the controller's touch screen. The Documentation tab says how.

Not affiliated with, endorsed by or supported by Danfoss. Experimental: tested on one controller
(firmware 4.2.1797).

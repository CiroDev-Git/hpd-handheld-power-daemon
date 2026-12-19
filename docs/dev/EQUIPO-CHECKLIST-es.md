<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Checklist [EQUIPO] — verificación en el dispositivo real

> Pasos que **no se pueden verificar sin hardware** (ROG Xbox Ally X /
> RC73XA u otro Ally). Cada punto indica el comando, qué observar y qué
> reportar. Todo lo de las secciones 1 a 5 ya está cubierto por tests
> unitarios con mocks; aquí se confirma el comportamiento real.
> Todo se instala desde el **release publicado** (binarios construidos por
> CI), nunca compilando en el dispositivo: descargar el tarball del release,
> instalarlo y reiniciar el servicio: `sudo systemctl restart hpd`.
> Lo que falte validar de una rama requiere antes cortar un release.

## 1. Límites AC/DC y `get_hardware_limits` (items 2 y 4)

1. En batería: `hpdctl status` y `busctl --system call dev.cirodev.hpd.PowerDaemon1
   /dev/cirodev/hpd/PowerDaemon1 dev.cirodev.hpd.PowerDaemon1
   GetHardwareLimits`. Anotar `(spl_min, spl_max, sppt_max, fppt_max)`.
2. Leer los límites crudos DC:
   `for a in ppt_pl1_spl ppt_pl2_sppt ppt_pl3_fppt; do echo $a; cat
   /sys/class/firmware-attributes/asus-armoury/attributes/$a/{min_value,max_value,current_value}; done`
3. Enchufar el cargador. Repetir 1 y 2. **Esperado:** el mínimo de SPPT
   pasa de 13 W (DC) a 14 W (AC) y `GetHardwareLimits` refleja el cambio
   sin reiniciar el demonio. Reportar ambas salidas.
4. Con `hpdctl ac-lock off` y enchufado: `hpdctl tdp set 8` (o `eco`).
   `journalctl -u hpd -n 50`: **no** debe haber errores
   "Backend write failed" en `ApplyPowerEnvelope`; SPPT escrito >= 14 W.
5. Desenchufar y repetir: el mínimo vuelve a 13 W.

## 2. Escrituras fuera del hilo async (item 5)

1. Mientras se hace `hpdctl tdp set 25` en bucle (`for i in $(seq 20); do
   hpdctl tdp set $((8 + i % 20)); done`), comprobar que `hpdctl status`
   sigue respondiendo con latencia normal.
2. `journalctl -u hpd -g "retrying once after settle"` — si aparece el
   reintento de 75 ms, confirmar que no hay stalls en otras llamadas D-Bus.
3. Reportar: `time hpdctl status` durante la ráfaga.

## 3. Runtime con 2 workers (item 6)

1. `ps -L -p $(pidof hpd-daemon) | wc -l` — contar hilos. **Esperado:** pocos
   (2 workers + hilo netlink + pool blocking bajo demanda), no ~16+.
2. Probar enchufar/desenchufar (monitor netlink con su propio runtime):
   `journalctl -fu hpd` debe mostrar el flanco AC en < 1 s.
3. Suspender/reanudar: debe aparecer "boot/resume" y reaplicarse el estado.

## 4. Fallbacks, hwmon, fsync, cpu_busy_pct (item 7)

1. **hwmon por directorio:** `for h in /sys/class/hwmon/hwmon*; do echo
   $h $(cat $h/name); done`; comparar con `hpdctl status` (temperaturas,
   RPM de ventilador presentes). Reportar si algún nodo `asus` /
   `asus_custom_fan_curve` está en índice >= 24.
2. **cpu_busy_pct compartido:** en dos terminales a la vez, `watch -n 0.5
   'busctl --system call dev.cirodev.hpd.PowerDaemon1 /dev/cirodev/hpd/PowerDaemon1
   dev.cirodev.hpd.PowerDaemon1 GetTelemetry | tr , "\n" | grep -A1
   cpu_busy'`. **Esperado:** ambos ven el mismo valor (se actualiza ~1 vez
   por segundo) y nunca desaparece entre muestras.
3. **fsync del directorio de estado:** `sudo strace -f -e trace=fsync,rename,openat -p
   $(pidof hpd-daemon)` y cambiar `hpdctl tdp set 12`. **Esperado:** `rename`
   de `state.tmp` seguido de `fsync` sobre `/var/lib/hpd`.
4. **Fallback 45/55:** solo relevante si el driver no expone `max_value`;
   verificar que existen `ppt_pl2_sppt/max_value` y `ppt_pl3_fppt/max_value`
   (si no existen, `GetHardwareLimits` debe dar SPPT 45 / FPPT 55).
5. `current_value` en instalación nueva enchufada: documentado en
   `POWER-ENFORCEMENT-GAPS.md`; confirmar que lee 35/45/55 W antes de que
   hpd escriba nada (`systemctl stop hpd`, reiniciar, leer, volver a arrancar).

## 5. platform_profile (item 8)

1. `ls /sys/class/platform-profile/` y `for d in
   /sys/class/platform-profile/*; do echo $d $(cat $d/name) $(cat
   $d/profile); done`; `cat /sys/firmware/acpi/platform_profile`.
   Reportar versión de kernel (`uname -r`) y qué handlers aparecen
   (`asus-wmi`, `amd-pmf`...).
2. `hpdctl power performance` / `balanced` / `power-saver`; verificar que
   cambia el `profile` del handler `asus-wmi` (no solo el nodo legacy).
3. Si el legacy lee `custom`: suspender/reanudar y confirmar en
   `journalctl -u hpd` que **no** hay "Backend write failed" para
   `ApplyPlatformProfile` y que `hpdctl status` no muestra `custom`.
4. En un kernel sin `/sys/class/platform-profile/`: el comportamiento debe
   ser idéntico al anterior (nodo legacy).

## 6. Shim PPD: validación (item 3) y nombre `UPower.PowerProfiles`

1. `busctl --system list | grep -i powerprofiles` — ¿qué nombres hay
   (`net.hadess.PowerProfiles`, `org.freedesktop.UPower.PowerProfiles`)?
   Reportar quién es dueño de cada uno (`busctl --system status <nombre>`).
2. Escritura inválida: `busctl --system set-property net.hadess.PowerProfiles
   /net/hadess/PowerProfiles net.hadess.PowerProfiles ActiveProfile s custom`
   → **debe fallar** (InvalidArgs) y `cat` del `platform_profile` no cambia.
   Con `performance` → debe aplicarse.
3. Applet de batería de Plasma: el selector de perfil funciona y refleja
   cambios hechos con `hpdctl power ...`.
4. `game-performance <juego>` (CachyOS): al lanzar sube a `performance`, al
   cerrar restaura el perfil anterior.
5. **Ambos nombres:** `busctl --system list | grep -i powerprofiles` debe
   mostrar `net.hadess.PowerProfiles` **y**
   `org.freedesktop.UPower.PowerProfiles`, ambos con `hpd-daemon` como dueño.
6. **Nombre nuevo, escritura inválida:** `busctl --system set-property
   org.freedesktop.UPower.PowerProfiles /org/freedesktop/UPower/PowerProfiles
   org.freedesktop.UPower.PowerProfiles ActiveProfile s custom` → **debe
   fallar** (InvalidArgs); con `performance` se aplica.
7. **Applet de Plasma 6.8:** ya no muestra "Power Profile: Not available";
   aparece el selector de perfil y refleja cambios hechos con
   `hpdctl power ...`.
8. `powerprofilesctl list` / `game-performance <juego>`: funcionan contra el
   nombre nuevo (un hold tomado por un nombre aparece en
   `ActiveProfileHolds` del otro).

## 7. Propuesta de hardening de systemd (NO aplicada)

Probar **a mano** con un drop-in (`sudo systemctl edit hpd`), no en el unit
del repo, hasta confirmar que todo funciona en el dispositivo:

```ini
[Service]
ProtectKernelTunables=yes
ReadWritePaths=/sys/class/hwmon /sys/class/drm /sys/class/firmware-attributes /sys/firmware/acpi /sys/class/platform-profile /sys/class/power_supply
RestrictAddressFamilies=AF_UNIX AF_NETLINK
SystemCallArchitectures=native
ProtectHostname=yes
UMask=0077
```

Procedimiento:

1. Línea base: `systemd-analyze security hpd` — anotar el puntaje y la lista.
2. Aplicar el drop-in, `sudo systemctl daemon-reload && sudo systemctl
   restart hpd`.
3. Medir otra vez: `systemd-analyze security hpd`. Reportar delta.
4. Ejercitar **todo**: cambiar TDP/preset, perfil, curva de ventilador
   (`cool set`, `cool set-custom`), GPU auto-follow, umbral de carga,
   enchufar/desenchufar, suspender/reanudar, `hpdctl status`.
5. Vigilar `journalctl -u hpd -f` y `dmesg | grep -i denied`: cualquier
   `EACCES`/`EROFS`/`EPERM` sobre sysfs indica una ruta que falta en
   `ReadWritePaths`; `AF_NETLINK` es necesario para udev y `AF_UNIX` para
   D-Bus. Reportar la ruta exacta que falle.
6. Ojo con `ProtectKernelTunables=yes`: monta `/sys` de solo lectura; las
   rutas de `ReadWritePaths` deben ser las que realmente se escriben
   (`firmware-attributes`, `platform-profile`, `hwmon` para las curvas,
   `drm` para `power_dpm_force_performance_level`/`pp_od_clk_voltage`).
   `UMask=0077` afecta a `state.toml` (el CLI no lo lee directamente, pero
   verificar `hpdctl status` tras un reinicio).

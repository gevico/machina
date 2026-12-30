/* SPDX-License-Identifier: GPL-2.0-only OR MIT */

#ifndef _DT_BINDINGS_MACHINA_REF_LA64_H
#define _DT_BINDINGS_MACHINA_REF_LA64_H

/* CPU interrupt line (HWI) that the EIOINTC output is wired to. */
#define REF_LA64_EIOINTC_HWI		3

/* PCH-PIC source numbers wired on the ref-la64 SoC. */
#define REF_LA64_PCH_PIC_IRQ_UART0	2
#define REF_LA64_PCH_PIC_IRQ_VIRTIO_BLK	3
#define REF_LA64_PCH_PIC_IRQ_RTC	6

/* Interrupt trigger type of the PCH-PIC sources: level, active high. */
#define REF_LA64_IRQ_LEVEL_HIGH		4

#endif

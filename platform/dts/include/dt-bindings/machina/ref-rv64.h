/* SPDX-License-Identifier: GPL-2.0-only OR MIT */

#ifndef _DT_BINDINGS_MACHINA_REF_RV64_H
#define _DT_BINDINGS_MACHINA_REF_RV64_H

/* PLIC source numbers wired on the ref-rv64 SoC. */
#define REF_RV64_PLIC_IRQ_VIRTIO_BLK	1
#define REF_RV64_PLIC_IRQ_UART0		10
#define REF_RV64_PLIC_IRQ_RTC		11
#define REF_RV64_PLIC_IRQ_VIRTIO_NET	12

/* Number of PLIC sources, as advertised through riscv,ndev. */
#define REF_RV64_PLIC_NDEV	95

#endif

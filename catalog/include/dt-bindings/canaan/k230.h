/* SPDX-License-Identifier: GPL-2.0-only OR MIT */

#ifndef _DT_BINDINGS_CANAAN_K230_H
#define _DT_BINDINGS_CANAAN_K230_H

/* PLIC source numbers wired on the K230 SoC. */
#define K230_PLIC_IRQ_UART0	16
#define K230_PLIC_IRQ_UART1	17
#define K230_PLIC_IRQ_UART2	18
#define K230_PLIC_IRQ_UART3	19
#define K230_PLIC_IRQ_UART4	20
#define K230_PLIC_IRQ_WDT0	107
#define K230_PLIC_IRQ_WDT1	108
#define K230_PLIC_IRQ_SD0	142
#define K230_PLIC_IRQ_SD1	144

/* Number of PLIC sources, as advertised through riscv,ndev. */
#define K230_PLIC_NDEV		207

#endif

#!/bin/sh

# PGO and coverage keep unused libbpf-rs functions. One of them calls
# bpf_program__assoc_struct_ops, which arrived in libbpf 1.7.
if pkg-config --atleast-version 1.7.0 libbpf
then
	echo ebpf
else
	echo vendored-libbpf
fi

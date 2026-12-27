<?php

function dollars(string $amount): string
{
    return number_format($amount, 2);
}
